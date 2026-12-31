pub(crate) use bifrost_dav_core::content_line::WriteError as VCardWriteError;
use bifrost_dav_core::content_line::{
    escape_text, fold_lines as fold_vcard_lines, param_value, text_value, unescape_param,
    unescape_text,
};

#[cfg(test)]
use bifrost_dav_core::content_line::escape_param;

use base64::Engine;
use bifrost_mime::media_type::{MediaType, is_token};
use bifrost_types::{
    AddressBookId, ContactAddress, ContactCard, ContactCorpus, ContactCreate, ContactEmail,
    ContactId, ContactOrganization, ContactPatch, ContactPhone, ContactPhoto, ContactPhotoState,
    ContactProvenance, FieldConstraint, FieldViolation, PayloadField, ProtocolKind,
};
use std::borrow::Cow;

mod component;
mod entries;
mod jobs;
mod name;
mod note;

use entries::{Groups, LineIds, ListEdit, Listed, Preference, edit_list, emptied, read_row};
use jobs::{Jobs, edit_organizations};
pub(crate) use note::NOTE_GONE;
use note::edit_note;

/// Projection failed because the resource body contains a malformed
/// content line. The caller degrades a single bad `.vcf` to a per-resource
/// skip routed through `failed_hrefs`
/// rather than failing the whole sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VCardParseError(pub(crate) String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedVCard {
    pub(crate) display_name: Option<String>,
    pub(crate) emails: Vec<ContactEmail>,
    pub(crate) phones: Vec<ContactPhone>,
    pub(crate) organizations: Vec<ContactOrganization>,
    first_title: Option<String>,
    pub(crate) addresses: Vec<ContactAddress>,
    pub(crate) notes: Option<bifrost_types::ContactNote>,
    pub(crate) photo_url: Option<String>,
    /// A whole vCard was read, so its inline photo is never `NotRead`:
    /// `Absent` when no PHOTO holds inline data (a URL-only PHOTO is
    /// `photo_url`), `Present` for the last decodable one, `Unavailable` when
    /// a PHOTO could not be decoded and none could.
    pub(crate) photo: ContactPhotoState,
}

pub(crate) fn contact_from_vcard(
    uri: String,
    address_book_id: Option<AddressBookId>,
    etag: Option<String>,
    data: &str,
) -> Result<ContactCard, VCardParseError> {
    let parsed = parse_vcard_for(data, false, &entries::owner(&uri))?;
    Ok(ContactCard {
        id: ContactId(uri.clone()),
        address_book_id: address_book_id.clone(),
        native_id: uri.clone(),
        version: etag.map(|tag| {
            bifrost_types::ServerVersion::etag(
                bifrost_types::Protocol::CardDav,
                bifrost_types::ObjectType::Contact,
                tag,
            )
        }),
        provenance: ContactProvenance {
            provider: ProtocolKind::CardDav,
            native: uri,
            address_book_native: address_book_id.map(|id| id.0),
        },
        // CardDAV has no auto-collected corpus; every vCard is a personal
        // contact.
        corpus: ContactCorpus::Main,
        display_name: parsed.display_name,
        emails: parsed.emails,
        phones: parsed.phones,
        organizations: parsed.organizations,
        addresses: parsed.addresses,
        notes: parsed.notes,
        photo_url: parsed.photo_url,
        photo: parsed.photo,
    })
}

/// Dedicated read-only directory projection: no personal-contact identity or
/// corpus. Only the directory renders units as a single department.
pub(crate) fn directory_from_vcard(
    data: &str,
) -> Result<Option<bifrost_types::DirectoryCard>, VCardParseError> {
    let parsed = parse_vcard_for(data, true, "")?;
    let primary = parsed
        .emails
        .iter()
        .position(|e| e.is_primary && !e.value.trim().is_empty())
        .or_else(|| {
            parsed
                .emails
                .iter()
                .position(|e| !e.value.trim().is_empty())
        });
    let Some(primary) = primary else {
        return Ok(None);
    };
    // A directory has a single display field for the department. Skip
    // standalone titles, then render the same units a personal card edits.
    let organization = parsed
        .organizations
        .iter()
        .find(|row| !row.company.is_empty() || !row.units.is_empty());
    let company = organization
        .map(|row| row.company.clone())
        .filter(|s| !s.is_empty());
    let department = organization
        .map(|row| {
            row.units
                .iter()
                .filter(|unit| !unit.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|s| !s.is_empty());
    Ok(Some(bifrost_types::DirectoryCard {
        email: parsed.emails[primary].value.trim().to_string(),
        additional_emails: parsed
            .emails
            .into_iter()
            .enumerate()
            .filter(|(index, e)| *index != primary && !e.value.trim().is_empty())
            .map(|(_, e)| e.value)
            .collect(),
        display_name: parsed.display_name,
        phones: parsed.phones.into_iter().map(|p| p.value).collect(),
        company,
        department,
        title: parsed.first_title,
        provider: ProtocolKind::CardDav,
    }))
}

const CONTROL_CHARACTER: &str = "contains a control character";

/// A URI value, written verbatim: RFC 6350 section 3.4 escapes TEXT only, so a
/// comma or semicolon in a URL goes on the wire bare. A URI has no escape form
/// at all, so every control character is refused, CR and LF included, since a
/// line break would start a new content line.
fn uri_value<'a>(field: &'static str, value: &'a str) -> Result<&'a str, VCardWriteError> {
    if value.chars().any(|ch| ch.is_ascii_control()) {
        return Err(VCardWriteError {
            field,
            reason: CONTROL_CHARACTER,
        });
    }
    Ok(value)
}

/// Validate before fetching or writing a card. A user copying a contact needs
/// to know which values would disappear or change meaning on the destination.
pub(crate) fn contact_field_violations(
    emails: &[ContactEmail],
    phones: &[ContactPhone],
    addresses: &[ContactAddress],
    photo: Option<&ContactPhoto>,
) -> Vec<FieldViolation> {
    let mut violations = Vec::new();
    for (field, indices) in [
        (
            PayloadField::Emails,
            unsupported_labels(emails.iter().map(|item| item.kind.as_deref())),
        ),
        (
            PayloadField::Phones,
            unsupported_labels(phones.iter().map(|item| item.kind.as_deref())),
        ),
        (
            PayloadField::Addresses,
            unsupported_labels(addresses.iter().map(|item| item.kind.as_deref())),
        ),
    ] {
        if !indices.is_empty() {
            violations.push(FieldViolation::items(
                field,
                indices,
                FieldConstraint::LabelUnsupported,
            ));
        }
    }

    // The shared writer emits structured ADR in both versions. It has no
    // mapping for the separately supplied mailing label.
    let formatted = addresses
        .iter()
        .enumerate()
        .filter_map(|(index, address)| address.formatted.is_some().then_some(index))
        .collect::<Vec<_>>();
    if !formatted.is_empty() {
        violations.push(FieldViolation::items(
            PayloadField::Addresses,
            formatted,
            FieldConstraint::FormattedUnsupported,
        ));
    }
    if photo
        .and_then(|photo| photo.media_type.as_deref())
        .is_some_and(media_type_unrepresentable)
    {
        violations.push(FieldViolation::field(
            PayloadField::Photo,
            FieldConstraint::MediaTypeUnsupported,
        ));
    }
    violations
}

/// A well-formed media type `photo_media` still refuses: valid RFC 2045
/// (`image/png;name=""`, an RFC 2231 `*` name, a tab before a parameter, an
/// essence character a data: URI cannot carry literally) but not something
/// the vCard writer can carry unchanged. That is the destination's limit, not
/// the caller's mistake, so it is a `Photo` violation rather than the
/// `Request(Malformed)` the writer's own refusal maps to. A value
/// `MediaType::parse` rejects, or a bare hint that is not a token, stays
/// malformed. Empty is absent here as in the writer.
fn media_type_unrepresentable(value: &str) -> bool {
    !value.is_empty()
        && photo_media(value).is_err()
        && value.contains('/')
        && MediaType::parse(value).is_ok()
}

fn unsupported_labels<'a>(labels: impl Iterator<Item = Option<&'a str>>) -> Vec<usize> {
    labels
        .enumerate()
        .filter_map(|(index, label)| {
            // TYPE=PREF changes the item's preference in both versions on read.
            // An empty label list would lose the caller's explicit label.
            let label = label?;
            (label.split(',').all(str::is_empty)
                || label
                    .split(',')
                    .any(|value| value.eq_ignore_ascii_case("pref")))
            .then_some(index)
        })
        .collect()
}

pub(crate) fn vcard_from_create(
    contact: &ContactCreate,
    uid: &str,
) -> Result<String, VCardWriteError> {
    let mut lines = LineWriter::new(VCardVersion::V4);
    lines.line("BEGIN:VCARD");
    lines.line("VERSION:4.0");
    lines.text("UID", "uid", &[uid])?;
    // N is mandatory in vCard 3.0 and expected by several servers even on a
    // 4.0 card; synthesize a minimal structured name from the display name so
    // a created card is not rejected for the missing property.
    append_n(&mut lines, contact.display_name.as_deref())?;
    append_contact_fields(&mut lines, contact)?;
    lines.line("END:VCARD");
    Ok(lines.out)
}

/// Apply `patch` to the source card, rewriting only what it changes. `None`
/// when that is nothing.
///
/// A form sends whole contacts back, so a field in the patch is no edit by
/// itself: each is compared with what the card shows. A user who corrected a
/// phone number expects the rest of the contact to stay as it is in every
/// client.
///
/// UID is not a patchable property, so it passes through verbatim with the
/// other unmodeled lines - including older locally-created values ending in
/// `.vcf`. Users expect an edit or move to keep the contact's identity in
/// other clients; stripping a filename-like suffix would change it for peers.
pub(crate) fn vcard_from_patch(
    current: &ContactCard,
    source: &str,
    patch: &ContactPatch,
) -> Result<Option<String>, VCardWriteError> {
    // Freshly emitted lines are written in the dialect the preserved VERSION
    // line keeps declaring.
    let version = detect_version(source);
    let groups = logical_line_groups(source).collect::<Vec<_>>();

    // A form can return CRLF for the LF it read. Treating that as a
    // rename would discard translations and sort keys on an unedited save.
    let submitted_name = patch
        .display_name
        .as_ref()
        .map(|name| lf_line_breaks(written_name(name.as_deref())));
    let rename = submitted_name.as_deref().filter(|name| {
        if name.is_empty() {
            // A name in the card can be one the contact does not show.
            groups.iter().any(|group| holds_name(group, version))
        } else {
            current.display_name.as_deref() != Some(*name)
        }
    });
    let structured_name = rename.and_then(|new| {
        let lines = groups
            .iter()
            .filter(|group| !group.nested && property_is(&group.logical, "N"))
            .filter_map(|group| read_line(&group.logical, version))
            .collect::<Vec<_>>();
        name::rewrite(&lines, current.display_name.as_deref(), new, version)
    });
    // A clear is an edit whatever the card shows, since it also removes a
    // photo the reader could not decode.
    let photo_url = patch
        .photo_url
        .as_ref()
        .filter(|url| url.is_none() || **url != current.photo_url);
    let photo = patch
        .photo
        .as_ref()
        .filter(|photo| photo.is_none() || photo.as_ref() != current.photo.photo());

    let owner = &entries::owner(&current.id.0);
    let mut companions = Groups::new(&groups);
    // In the order the new lines are written.
    let edits = [
        edit_list(
            &groups,
            owner,
            patch.emails.as_deref(),
            version,
            &mut companions,
        )?,
        edit_list(
            &groups,
            owner,
            patch.phones.as_deref(),
            version,
            &mut companions,
        )?,
        edit_organizations(&groups, owner, patch.organizations.as_deref(), version)?,
        edit_list(
            &groups,
            owner,
            patch.addresses.as_deref(),
            version,
            &mut companions,
        )?,
        edit_note(&groups, owner, patch.notes.as_ref(), version)?,
    ];

    let mut replacement = LineWriter::new(version);
    if let Some(new) = rename {
        append_fn(&mut replacement, Some(new))?;
        if let Some(parts) = &structured_name {
            name::append(&mut replacement, parts)?;
        }
    }
    for edit in edits.iter().flatten() {
        replacement.out.push_str(&edit.out);
    }
    append_photo(&mut replacement, photo_url.and_then(Option::as_deref))?;
    append_inline_photo(&mut replacement, photo.and_then(Option::as_ref))?;

    let replaced = |index: usize| {
        edits
            .iter()
            .flatten()
            .any(|edit: &ListEdit| edit.replaced.contains(&index))
    };
    let mut goes = groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            // The card of an assistant belongs to someone else: a user who
            // edits the contact's phones does not expect the assistant's to
            // go.
            !group.nested
                && (replaced(index)
                    || match property_name(&group.logical).as_deref() {
                        // SORT-STRING spells the old name for sorting. Without
                        // it a client sorts by N.
                        Some("FN" | "SORT-STRING") => rename.is_some(),
                        Some("N") => structured_name.is_some(),
                        Some("PHOTO") => {
                            should_replace_photo(group, photo_url.is_some(), photo.is_some())
                        }
                        _ => false,
                    })
        })
        .collect::<Vec<_>>();
    if replacement.out.is_empty() && !goes.contains(&true) {
        return Ok(None);
    }
    let emptied = emptied(&groups, &goes, &replacement.out);
    for (group, goes) in groups.iter().zip(&mut goes) {
        *goes |= companions.drops(group, &emptied);
    }

    let has_fn = groups
        .iter()
        .any(|group| !group.nested && property_is(&group.logical, "FN"));
    if rename.is_none() && !has_fn && version != VCardVersion::V21 {
        // vCard 3.0 and 4.0 require FN (2.1 does not), so one is synthesized from the name the server's
        // card projects (its N). That name is the server's data, not the
        // caller's, so a control character in it must not fail the caller's
        // edit: the derived FN drops exactly the controls TEXT cannot carry,
        // and the N line itself is preserved verbatim.
        let derived = current.display_name.as_deref().map(writable_text);
        let mut name = LineWriter::new(version);
        append_fn(&mut name, derived.as_deref())?;
        replacement.out.insert_str(0, &name.out);
    }

    // Re-emit preserved lines verbatim (including their original fold
    // continuations), so a long unmodeled folded line round-trips byte for
    // byte.
    let at = insertion_point(&groups);
    let mut out = String::new();
    for (index, (group, goes)) in groups.iter().zip(goes).enumerate() {
        if index == at {
            out.push_str(&replacement.out);
        }
        if !goes {
            group.push_verbatim(&mut out);
        }
    }
    if at == groups.len() {
        out.push_str(&replacement.out);
    }
    // An update made twice writes the same lines over themselves.
    Ok((out != source).then_some(out))
}

/// The index of the line that new lines go ahead of: the END of the card.
fn insertion_point(groups: &[LineGroup<'_>]) -> usize {
    let own = |name: &str| {
        groups
            .iter()
            .rposition(|group| !group.nested && property_is(&group.logical, name))
    };
    let at = own("END")
        .or_else(|| {
            // An assistant's card that never ends takes in every line after
            // it, so with no END of its own the contact's new lines go ahead
            // of it.
            let open = groups.last().is_some_and(|group| group.depth > 0);
            open.then(|| {
                groups
                    .iter()
                    .rposition(|group| !group.nested && group.anchors_agent)
            })
            .flatten()
        })
        .unwrap_or(groups.len());
    // A note that ends in an unfinished soft break would absorb the first new
    // line, so the edit would vanish on the next read. Only the last property
    // can be in that state, and one ahead of an assistant's card, which stays;
    // any other has a continuation.
    match at.checked_sub(1) {
        Some(before) if groups[before].dangling => before,
        _ => at,
    }
}

/// Refuse, before the card is fetched, every patched value the writer cannot
/// write. `ContactPatch` promises refusal before any I/O, and the splice in
/// `vcard_from_patch` needs the fetched card. No encoder refusal depends on
/// the card but one: the version only picks a line form, a kept group or
/// parameter is the card's own, and a rewritten N or ADR holds what is checked
/// here plus server text made writable. So the check is the writer itself, run
/// against no card for every version, and cannot drift from what the splice
/// would refuse. The exceptions are about derived lines, which only the card
/// has: a preference one holds, a note that is one, and organizations that
/// keep two of them apart.
pub(crate) fn check_patch(patch: &ContactPatch) -> Result<(), VCardWriteError> {
    for version in [VCardVersion::V21, VCardVersion::V3, VCardVersion::V4] {
        let mut lines = LineWriter::new(version);
        if let Some(display_name) = &patch.display_name {
            append_fn(&mut lines, display_name.as_deref())?;
        }
        append_list(&mut lines, patch.emails.as_deref())?;
        append_list(&mut lines, patch.phones.as_deref())?;
        append_organizations(&mut lines, patch.organizations.as_deref())?;
        append_list(&mut lines, patch.addresses.as_deref())?;
        append_notes(
            &mut lines,
            patch
                .notes
                .as_ref()
                .and_then(bifrost_types::ContactNoteEdit::text),
        )?;
        append_photo(
            &mut lines,
            patch.photo_url.as_ref().and_then(Option::as_deref),
        )?;
        append_inline_photo(&mut lines, patch.photo.as_ref().and_then(Option::as_ref))?;
    }
    Ok(())
}

/// vCard version the card declares. It picks the dialect of every line bifrost
/// emits; the reader accepts most forms on any version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VCardVersion {
    V21,
    V3,
    V4,
}

fn detect_version(source: &str) -> VCardVersion {
    for group in logical_line_groups(source).filter(|group| !group.nested) {
        let head = group.logical.as_ref();
        if property_name(head).as_deref() == Some("VERSION") {
            let value = head.split_once(':').map(|(_, value)| value).unwrap_or("");
            for (major, version) in [
                ("2.", VCardVersion::V21),
                ("3.", VCardVersion::V3),
                ("4.", VCardVersion::V4),
            ] {
                if value.trim().starts_with(major) {
                    return version;
                }
            }
        }
    }
    // No VERSION line: default to 4.0, matching the create path.
    VCardVersion::V4
}

/// The physical-line budget, line break excluded.
const LINE_OCTETS: usize = 75;

/// Emits finished physical lines in one version's dialect.
///
/// vCard 3.0 and 4.0 escape TEXT with backslashes and fold anywhere. vCard 2.1
/// has neither: a backslash is an ordinary character, unfolding keeps the
/// leading whitespace (so a fold inside a word would put a space in it), the
/// default charset is ASCII, and a line break or a separator inside a value
/// needs quoted-printable. A user whose old card is edited here expects the
/// new values to look right in the client that wrote the card, so a 2.1 card
/// gets 2.1 lines.
struct LineWriter {
    version: VCardVersion,
    out: String,
}

impl LineWriter {
    fn new(version: VCardVersion) -> Self {
        Self {
            version,
            out: String::new(),
        }
    }

    /// A line that needs no value encoding. A 2.1 line is left whole however
    /// long it is, since a fold would change it.
    fn line(&mut self, line: &str) {
        if self.version == VCardVersion::V21 {
            self.out.push_str(line);
            self.out.push_str("\r\n");
        } else {
            self.out.push_str(&fold_vcard_lines(vec![line.to_string()]));
        }
    }

    /// A TEXT property. More than one component makes it a structured value,
    /// joined by bare semicolons. Every version refuses the same characters,
    /// so a refusal never depends on the card.
    fn text(
        &mut self,
        head: &str,
        field: &'static str,
        components: &[&str],
    ) -> Result<(), VCardWriteError> {
        let escaped = components
            .iter()
            .map(|value| text_value(field, value))
            .collect::<Result<Vec<_>, _>>()?;
        if self.version != VCardVersion::V21 {
            self.line(&format!("{head}:{}", escaped.join(";")));
            return Ok(());
        }
        // ORG is structured even when only the company is supplied.
        // A bare semicolon there would invent a department on the next read.
        let structured = components.len() > 1 || property_is(head, "ORG");
        let line = format!("{head}:{}", components.join(";"));
        let plain = line.len() <= LINE_OCTETS
            && components.iter().all(|value| {
                value
                    .bytes()
                    .all(|byte| matches!(byte, b' '..=b'~') && byte != b'\\')
                    && !value.starts_with(' ')
                    && !value.ends_with(' ')
                    && (!structured || !value.contains(';'))
            });
        if plain {
            self.line(&line);
        } else {
            self.quoted_printable(head, components);
        }
        Ok(())
    }

    /// A 2.1 TEXT property as quoted-printable, wrapped with soft breaks. The
    /// property head is never broken, even when it alone exceeds the budget.
    /// No `:` or leading space reaches a wrapped line, so none of them can be
    /// taken for a property or an ordinary fold.
    fn quoted_printable(&mut self, head: &str, components: &[&str]) {
        let start = self.out.len();
        self.out.push_str(head);
        if !components.iter().all(|value| value.is_ascii()) {
            self.out.push_str(";CHARSET=UTF-8");
        }
        self.out.push_str(";ENCODING=QUOTED-PRINTABLE:");
        let mut width = self.out.len() - start;
        let mut unit = String::new();
        for (index, component) in components.iter().enumerate() {
            if index > 0 {
                self.quoted_printable_unit(";", &mut width);
            }
            let component = lf_line_breaks(component);
            for (at, ch) in component.char_indices() {
                unit.clear();
                let edge =
                    at == 0 || at + ch.len_utf8() == component.len() || width + 1 >= LINE_OCTETS;
                match ch {
                    '\n' => unit.push_str("=0D=0A"),
                    ' ' if !edge => unit.push(' '),
                    '!'..='~' if !matches!(ch, '=' | '\\' | ';' | ':') => unit.push(ch),
                    _ => {
                        for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                            unit.push('=');
                            push_hex(&mut unit, byte);
                        }
                    }
                }
                self.quoted_printable_unit(&unit, &mut width);
            }
        }
        self.out.push_str("\r\n");
    }

    /// Append one unbreakable unit, keeping room for the soft break's `=`.
    fn quoted_printable_unit(&mut self, unit: &str, width: &mut usize) {
        if *width + unit.len() >= LINE_OCTETS {
            self.out.push_str("=\r\n");
            *width = 0;
        }
        self.out.push_str(unit);
        *width += unit.len();
    }

    /// A 2.1 inline photo: the head whole, then the payload on indented lines
    /// closed by the blank line 2.1 ends a base64 value with.
    fn base64_photo(&mut self, type_param: &str, data: &str) {
        self.out.push_str("PHOTO;ENCODING=BASE64");
        self.out.push_str(type_param);
        self.out.push(':');
        let mut rest = data;
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at(rest.len().min(LINE_OCTETS - 1));
            self.out.push_str("\r\n ");
            self.out.push_str(chunk);
            rest = tail;
        }
        self.out.push_str("\r\n\r\n");
    }
}

/// CRLF and a lone CR are each one line break, which the contact model
/// spells LF.
fn lf_line_breaks(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

/// Carries a label or photo media type that a 2.1 parameter cannot hold,
/// percent-encoded. 2.1 has no quoted parameter value, so a reader would end
/// `TYPE="desk:west"` at the colon and show the rest as part of the address.
/// Other clients skip the unknown parameter and still read the value; ours
/// reads it back as a TYPE.
const EXTENDED_TYPE_PARAM: &str = "X-BIFROST-TYPE";

fn v21_type_param(value: &str) -> String {
    let literal = |byte: u8| byte.is_ascii_alphanumeric() || b"-_+".contains(&byte);
    // An unlisted word (`mobile`, `PNG`) stays a plain TYPE: deployed 2.1
    // clients write and read such words.
    if value.bytes().all(literal) {
        return format!("TYPE={value}");
    }
    let mut param = format!("{EXTENDED_TYPE_PARAM}=");
    percent_encode_into(&mut param, value, literal);
    param
}

/// The lines of rows that are all new.
fn append_list<T: Listed>(
    lines: &mut LineWriter,
    rows: Option<&[T]>,
) -> Result<(), VCardWriteError> {
    for row in rows.unwrap_or_default() {
        let preference = Preference::primary(row.is_primary(), lines.version);
        row.append(lines, preference)?;
    }
    Ok(())
}

fn append_contact_fields(
    lines: &mut LineWriter,
    contact: &ContactCreate,
) -> Result<(), VCardWriteError> {
    append_fn(lines, contact.display_name.as_deref())?;
    append_list(lines, Some(&contact.emails))?;
    append_list(lines, Some(&contact.phones))?;
    append_organizations(lines, Some(&contact.organizations))?;
    append_list(lines, Some(&contact.addresses))?;
    append_notes(lines, contact.notes.as_ref().map(|note| note.text.as_str()))?;
    append_photo(lines, contact.photo_url.as_deref())
}

fn append_fn(lines: &mut LineWriter, display_name: Option<&str>) -> Result<(), VCardWriteError> {
    lines.text("FN", "display name", &[written_name(display_name)])
}

/// Whether the line holds a name, or something to sort one by, that clearing
/// the name removes.
fn holds_name(group: &LineGroup<'_>, version: VCardVersion) -> bool {
    !group.nested
        && read_line(&group.logical, version).is_some_and(|line| {
            let texts = match line.name.as_str() {
                "FN" | "SORT-STRING" => vec![line.text(&line.value)],
                "N" => split_components(&line),
                _ => return false,
            };
            line.param("SORT-AS").next().is_some() || texts.iter().any(|text| has_text(text))
        })
}

/// Whether a name, or a part of one, is there at all. One of spaces shows as
/// nothing, so it is none, for the reader and the writer alike.
fn has_text(name: &str) -> bool {
    !name.trim().is_empty()
}

/// The display name as it is written.
fn written_name(display_name: Option<&str>) -> &str {
    display_name
        .filter(|name| has_text(name))
        .unwrap_or_default()
}

/// Server text without the controls TEXT cannot carry, so that re-encoding it
/// cannot fail the caller's edit.
fn writable_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_ascii_control() || matches!(ch, '\t' | '\r' | '\n'))
        .collect()
}

fn append_n(lines: &mut LineWriter, display_name: Option<&str>) -> Result<(), VCardWriteError> {
    // Place the whole display name in the family-name slot; the remaining four
    // structured components stay empty. This is a deliberately minimal but
    // RFC-valid N so 3.0-strict servers accept the card. A display name can be
    // a company, a department or a person in any name order, so it is not split
    // into guessed parts.
    let family = written_name(display_name);
    lines.text("N", "display name", &[family, "", "", "", ""])
}

fn append_email(
    lines: &mut LineWriter,
    email: &ContactEmail,
    preference: Preference,
) -> Result<(), VCardWriteError> {
    let types = type_param("email type", email.kind.as_deref(), lines.version)?;
    let head = format!("EMAIL{types}{}", preference.params());
    lines.text(&head, "email", &[&email.value])
}

fn append_phone(
    lines: &mut LineWriter,
    phone: &ContactPhone,
    preference: Preference,
) -> Result<(), VCardWriteError> {
    let types = type_param("phone type", phone.kind.as_deref(), lines.version)?;
    let head = format!("TEL{types}{}", preference.params());
    lines.text(&head, "phone", &[&phone.value])
}

fn append_organizations(
    lines: &mut LineWriter,
    organizations: Option<&[ContactOrganization]>,
) -> Result<(), VCardWriteError> {
    if let Some(edit) = edit_organizations(&[], "", organizations, lines.version)? {
        lines.out.push_str(&edit.out);
    }
    Ok(())
}

fn append_address(
    lines: &mut LineWriter,
    address: &ContactAddress,
    preference: Preference,
) -> Result<(), VCardWriteError> {
    let types = type_param("address type", address.kind.as_deref(), lines.version)?;
    // The 7 ADR components are: po-box; extended; street; locality; region;
    // postal; country. The model has lines of a street and does not say which
    // is a po box, so a new address has them all in the street component. An
    // edited one keeps each where the card had it (`entries`).
    let street = address
        .street
        .iter()
        .map(|line| lf_line_breaks(line))
        .collect::<Vec<_>>()
        .join("\n");
    let part = |value: &Option<String>| value.clone().unwrap_or_default();
    let parts = [
        ("address street", street),
        ("address locality", part(&address.locality)),
        ("address region", part(&address.region)),
        ("address postal code", part(&address.postal_code)),
        ("address country", part(&address.country)),
    ];
    // The line is written as one value; name the component a refusal is
    // about.
    for (field, value) in &parts {
        text_value(field, value)?;
    }
    let mut components = vec!["", ""];
    components.extend(parts.iter().map(|(_, value)| value.as_str()));
    let head = format!("ADR{types}{}", preference.params());
    lines.text(&head, "address", &components)
}

fn append_notes(lines: &mut LineWriter, notes: Option<&str>) -> Result<(), VCardWriteError> {
    if let Some(text) = notes.filter(|text| !text.is_empty()) {
        lines.text("NOTE", "notes", &[&lf_line_breaks(text)])?;
    }
    Ok(())
}

fn append_photo(lines: &mut LineWriter, photo_url: Option<&str>) -> Result<(), VCardWriteError> {
    if let Some(photo_url) = photo_url {
        // A data: URI is inline bytes to every reader, this crate's included,
        // so written here it would land in the inline lane: it could
        // supersede the inline photo on read, and a later photo_url clear
        // would leave it behind. Inline bytes go through `photo`.
        if data_uri_rest(&unescape_text(photo_url)).is_some() {
            return Err(VCardWriteError {
                field: "photo url",
                reason: DATA_URI_PHOTO_URL,
            });
        }
        // The write domain is what rereads unchanged and a URL clear removes.
        // An empty link reads as no photo, so it would be acknowledged and
        // then vanish; `Some(None)` is the clear. A backslash is not a URI
        // character (RFC 3986 percent-encodes it), and the reader undoes
        // TEXT escapes older writers left on URI values, so `\n` written here
        // would read back as a line break. Every TEXT escape starts with a
        // backslash, so refusing it makes every accepted value reread intact.
        if photo_url.is_empty() {
            return Err(VCardWriteError {
                field: "photo url",
                reason: EMPTY_PHOTO_URL,
            });
        }
        if photo_url.contains('\\') {
            return Err(VCardWriteError {
                field: "photo url",
                reason: BACKSLASH_PHOTO_URL,
            });
        }
        let marker = match lines.version {
            VCardVersion::V21 => "URL",
            VCardVersion::V3 | VCardVersion::V4 => "URI",
        };
        lines.line(&format!(
            "PHOTO;VALUE={marker}:{}",
            uri_value("photo url", photo_url)?
        ));
    }
    Ok(())
}

fn append_inline_photo(
    lines: &mut LineWriter,
    photo: Option<&ContactPhoto>,
) -> Result<(), VCardWriteError> {
    let Some(photo) = photo else {
        return Ok(());
    };
    let media = photo
        .media_type
        .as_deref()
        .filter(|value| !value.is_empty());
    let media_type = media;
    let media = media.map(photo_media).transpose()?;
    if photo.data.is_empty() {
        // The binary forms read an empty payload as no usable picture, so the
        // replacement would be acknowledged and then show as unreadable.
        return Err(VCardWriteError {
            field: "photo",
            reason: EMPTY_PHOTO,
        });
    }
    let data = base64::engine::general_purpose::STANDARD.encode(&photo.data);
    let version = lines.version;
    match (version, media) {
        // 2.1 carries the bytes as BASE64 whatever their media type, so a
        // client that knows no data: URI still shows the picture.
        (VCardVersion::V21, media) => {
            let type_param = match (&media, media_type) {
                (Some(PhotoMedia::Hint(hint)), _) => v21_type_param(&hint.to_uppercase()),
                (
                    Some(PhotoMedia::Full {
                        top,
                        subtype,
                        params,
                    }),
                    _,
                ) if params.is_empty()
                    && top.eq_ignore_ascii_case("image")
                    && v21_type_param(subtype).starts_with("TYPE=") =>
                {
                    v21_type_param(&subtype.to_uppercase())
                }
                (Some(PhotoMedia::Full { .. }), Some(media_type)) => v21_type_param(media_type),
                _ => String::new(),
            };
            let separator = if type_param.is_empty() { "" } else { ";" };
            lines.base64_photo(&format!("{separator}{type_param}"), &data);
        }
        // A parameterised type goes out as a data: URI on 3.0 and 4.0: a
        // 3.0 TYPE hint has no room for parameters, and the data: form
        // carries them percent-encoded, which the reader undoes.
        (
            _,
            Some(PhotoMedia::Full {
                top,
                subtype,
                params,
            }),
        ) if !params.is_empty() => {
            let meta = data_uri_meta(top, subtype, &params);
            let head = if version == VCardVersion::V3 {
                "PHOTO;VALUE=URI"
            } else {
                "PHOTO"
            };
            lines.line(&format!("{head}:data:{meta};base64,{data}"));
        }
        // 3.0 binary form: ENCODING=b with a bare image-format TYPE hint. It
        // carries an image hint (`PNG`) or a plain `image/<subtype>`, which
        // the contract treats as the same value.
        (VCardVersion::V3, None) => lines.line(&format!("PHOTO;ENCODING=b:{data}")),
        (VCardVersion::V3, Some(PhotoMedia::Hint(hint))) => {
            lines.line(&format!(
                "PHOTO;ENCODING=b;TYPE={}:{data}",
                hint.to_uppercase()
            ));
        }
        (VCardVersion::V3, Some(PhotoMedia::Full { top, subtype, .. }))
            if top.eq_ignore_ascii_case("image") =>
        {
            lines.line(&format!(
                "PHOTO;ENCODING=b;TYPE={}:{data}",
                subtype.to_uppercase()
            ));
        }
        // Any other full type cannot be a 3.0 TYPE hint: a reader expands a
        // bare hint to image/<hint>, so application/octet-stream would come
        // back as image/octet-stream. 3.0 allows a URI-valued PHOTO, and a
        // data: URI carries the media type verbatim - the form servers
        // themselves serve on 3.0 cards. A user who re-saves a photo expects
        // the server to keep what it gave us, not a relabeled file.
        (VCardVersion::V3, Some(PhotoMedia::Full { top, subtype, .. })) => {
            lines.line(&format!(
                "PHOTO;VALUE=URI:data:{top}/{subtype};base64,{data}"
            ));
        }
        // 4.0 inline form is a data: URI value; a bare hint maps to
        // image/<hint>, and an absent type to application/octet-stream.
        (VCardVersion::V4, media) => {
            let media_type = match media {
                None => "application/octet-stream".to_string(),
                Some(PhotoMedia::Hint(hint)) => format!("image/{}", hint.to_ascii_lowercase()),
                Some(PhotoMedia::Full { top, subtype, .. }) => format!("{top}/{subtype}"),
            };
            lines.line(&format!("PHOTO:data:{media_type};base64,{data}"));
        }
    }
    Ok(())
}

/// A photo media type the writer can carry without changing it.
enum PhotoMedia<'a> {
    /// A bare image-format hint (`PNG`).
    Hint(&'a str),
    /// A `type/subtype` media type with its RFC 2045 parameters, each value
    /// with quoting and quoted-pairs resolved.
    Full {
        top: &'a str,
        subtype: &'a str,
        params: Vec<(String, String)>,
    },
}

const UNREPRESENTABLE_MEDIA_TYPE: &str = "is not a type/subtype or image hint of URI-safe token characters with well-formed ASCII parameters";

const DATA_URI_PHOTO_URL: &str = "is a data: URI; inline photo bytes are written through photo";

const EMPTY_PHOTO: &str = "has no bytes; a photo is cleared with None";

const EMPTY_PHOTO_URL: &str = "is empty; a photo url is cleared with None";

const BACKSLASH_PHOTO_URL: &str = "contains a backslash, which a URI must percent-encode";

/// Bytes a data: URI component carries literally; every other byte is
/// percent-encoded. The same set bounds a media type essence, so the essence
/// needs no encoding at all.
fn is_data_uri_literal(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!$&-_.+".contains(&byte)
}

/// Validate a photo media type. This is the single rule for both directions:
/// the writer refuses what it rejects, and a reader keeps a media type only
/// when it passes, so every media type a read reports can be written back.
///
/// The essence goes into a data: URI or a 3.0 TYPE parameter unencoded, so
/// it is held to RFC 6838 restricted-name characters that are also literal
/// in a URI (no `#`, which starts a fragment, and no `%`, which reads as an
/// escape). Parameters follow strict RFC 2045 (ASCII, quoted strings
/// allowed); they travel only in the data: form, where each name and
/// decoded value is percent-encoded on its own. RFC 2231 extended or
/// sectioned names (`*`) are refused, since the data: form has its own
/// encoding, and so are empty values, which RFC 2397 has no spelling for.
fn photo_media(value: &str) -> Result<PhotoMedia<'_>, VCardWriteError> {
    if value.chars().any(|ch| ch.is_ascii_control()) {
        return Err(VCardWriteError {
            field: "photo media type",
            reason: CONTROL_CHARACTER,
        });
    }
    let refused = || VCardWriteError {
        field: "photo media type",
        reason: UNREPRESENTABLE_MEDIA_TYPE,
    };
    let token = |part: &str| !part.is_empty() && part.bytes().all(is_data_uri_literal);
    let (essence, has_params) = match value.split_once(';') {
        Some((essence, _)) => (essence.trim_end_matches([' ', '\t']), true),
        None => (value, false),
    };
    let Some((top, subtype)) = essence.split_once('/') else {
        // A bare hint is a 3.0 TYPE value and cannot carry parameters.
        return (!has_params && token(value))
            .then_some(PhotoMedia::Hint(value))
            .ok_or_else(refused);
    };
    if !(token(top) && token(subtype)) {
        return Err(refused());
    }
    let mut params = Vec::new();
    if has_params {
        let parsed = MediaType::parse(value).map_err(|_| refused())?;
        for param in parsed.params() {
            if param.name().contains('*') || param.value().is_empty() {
                return Err(refused());
            }
            params.push((param.name().to_string(), param.value().to_string()));
        }
    }
    Ok(PhotoMedia::Full {
        top,
        subtype,
        params,
    })
}

/// The `type/subtype;name=value...` part of a data: URI, each parameter name
/// and value percent-encoded on its own so a `;`, `=` or `,` inside a value
/// cannot read as structure.
fn data_uri_meta(top: &str, subtype: &str, params: &[(String, String)]) -> String {
    let mut meta = format!("{top}/{subtype}");
    for (name, value) in params {
        meta.push(';');
        percent_encode_into(&mut meta, name, is_data_uri_literal);
        meta.push('=');
        percent_encode_into(&mut meta, value, is_data_uri_literal);
    }
    meta
}

fn percent_encode_into(out: &mut String, value: &str, literal: impl Fn(u8) -> bool) {
    for byte in value.bytes() {
        if literal(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            push_hex(out, byte);
        }
    }
}

fn push_hex(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(char::from(HEX[usize::from(byte >> 4)]));
    out.push(char::from(HEX[usize::from(byte & 0x0f)]));
}

/// Undo RFC 3986 percent-encoding; `None` on a malformed escape.
fn percent_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            // `from_str_radix` alone would take a sign as a digit (`%+A`).
            let hex = bytes
                .get(index + 1..index + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Some(out)
}

/// The text after a `data:` scheme, matched ASCII case-insensitively as RFC
/// 3986 requires of every scheme.
fn data_uri_rest(value: &str) -> Option<&str> {
    strip_scheme(value, "data:")
}

fn strip_scheme<'a>(value: &'a str, scheme: &str) -> Option<&'a str> {
    let head = value.get(..scheme.len())?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| &value[scheme.len()..])
}

fn should_replace_photo(group: &LineGroup<'_>, url: bool, inline: bool) -> bool {
    let Ok(content) = split_content_line(&group.logical) else {
        return false;
    };
    match photo_lane(&content.value, &content.params) {
        PhotoLane::Url(_) => url,
        // A user clearing or replacing a picture expects the old PHOTO
        // line to go away even when its bytes cannot be identified or read.
        PhotoLane::Other => inline,
    }
}

/// Property name of a content line, group prefix stripped and uppercased.
/// `item1.X-ABLabel;...:value` -> `X-ABLABEL`.
fn property_name(line: &str) -> Option<String> {
    let name = bare_property_name(line);
    (!name.is_empty()).then(|| name.to_ascii_uppercase())
}

fn property_is(line: &str, name: &str) -> bool {
    bare_property_name(line).eq_ignore_ascii_case(name)
}

fn bare_property_name(line: &str) -> &str {
    let (name_and_params, _) = line.split_once(':').unwrap_or((line, ""));
    let name = name_and_params
        .split_once(';')
        .map(|(name, _)| name)
        .unwrap_or(name_and_params);
    name.rsplit_once('.').map(|(_, name)| name).unwrap_or(name)
}

/// Group prefix of a content line, without the trailing dot, when present.
/// `item1.EMAIL;TYPE=work:a@b` -> `Some("item1")`.
fn line_group_prefix(line: &str) -> Option<&str> {
    let (name_and_params, _) = line.split_once(':').unwrap_or((line, ""));
    let name = name_and_params
        .split_once(';')
        .map(|(name, _)| name)
        .unwrap_or(name_and_params);
    name.rsplit_once('.').map(|(group, _)| group)
}

/// `owner` names the card for the ids of its entries.
fn parse_vcard_for(
    data: &str,
    directory: bool,
    owner: &str,
) -> Result<ParsedVCard, VCardParseError> {
    let mut parsed = ParsedVCard {
        display_name: None,
        emails: Vec::new(),
        phones: Vec::new(),
        organizations: Vec::new(),
        first_title: None,
        addresses: Vec::new(),
        notes: None,
        photo_url: None,
        photo: ContactPhotoState::Absent,
    };
    let mut jobs = Jobs::default();
    let mut structured_name: Option<String> = None;
    let mut email_preferences = Vec::new();
    let mut phone_preferences = Vec::new();
    let mut address_preferences = Vec::new();
    let [mut email_ids, mut phone_ids, mut address_ids, mut note_ids] =
        [(); 4].map(|()| LineIds::new(owner));

    // Only quoted-printable text needs the version; most cards hold none.
    let mut is_v21 = None;
    // The grouping the patch writer uses, so an edit removes exactly the lines
    // a read took the value from. An assistant's card inside this one is not
    // the contact's data, and an unreadable line in it does not hide the
    // contact.
    for (index, group) in logical_line_groups(data).enumerate() {
        let line = group.logical.as_ref();
        if group.nested || line.is_empty() {
            continue;
        }
        let mut content = split_content_line(line).map_err(VCardParseError)?;
        content.encoded_backslash_is_literal = content.is_quoted_printable()
            && *is_v21.get_or_insert_with(|| detect_version(data) == VCardVersion::V21);
        let name = content.name.as_str();
        let raw_value = content.value.as_str();
        let value = content.text(raw_value);
        match name {
            // A blank name line hides no name the card has. A form sends back
            // what it was shown, so hiding one would clear it on the next save.
            "FN" if has_text(&value) => parsed.display_name = Some(value),
            "N" => {
                structured_name = name::display(&split_components(&content)).or(structured_name);
            }
            "EMAIL" => {
                let email: Option<ContactEmail> = read_row(line, &content, &mut email_ids);
                if let Some(mut email) =
                    email.filter(|email| !directory || !email.value.trim().is_empty())
                {
                    email.is_primary = has_type_primary(&content.params);
                    parsed.emails.push(email);
                    email_preferences.push(preference_ordinal(&content.params));
                }
            }
            "TEL" => {
                let phone: Option<ContactPhone> = read_row(line, &content, &mut phone_ids);
                if let Some(mut phone) = phone {
                    phone.is_primary = has_type_primary(&content.params);
                    parsed.phones.push(phone);
                    phone_preferences.push(preference_ordinal(&content.params));
                }
            }
            "ORG" => jobs.read(index, line, &content),
            "TITLE" => {
                if directory && parsed.first_title.is_none() && !value.is_empty() {
                    parsed.first_title = Some(value);
                }
                jobs.read(index, line, &content);
            }
            "ADR" => {
                let address: Option<ContactAddress> = read_row(line, &content, &mut address_ids);
                if let Some(mut address) = address {
                    address.is_primary = has_type_primary(&content.params);
                    parsed.addresses.push(address);
                    address_preferences.push(preference_ordinal(&content.params));
                }
            }
            "NOTE" if !value.is_empty() => {
                parsed.notes = Some(bifrost_types::ContactNote {
                    id: Some(note_ids.mint(line, &content)),
                    text: value,
                });
            }
            "PHOTO" => {
                if let PhotoLane::Url(url) = photo_lane(raw_value, &content.params) {
                    // An empty link is no photo: it neither hides an earlier
                    // URL nor marks the inline photo unavailable.
                    if !url.is_empty() {
                        parsed.photo_url = Some(url);
                    }
                } else if let Some(photo) = inline_photo(raw_value, &content.params) {
                    // Users expect a usable picture to survive a malformed duplicate.
                    parsed.photo = ContactPhotoState::Present(photo);
                } else if !matches!(parsed.photo, ContactPhotoState::Present(_)) {
                    // A PHOTO that is neither a usable URL nor decodable
                    // inline data: the card holds a photo this read could not
                    // decode, which is not the same as holding none.
                    parsed.photo = ContactPhotoState::Unavailable;
                }
            }
            _ => {}
        }
    }

    parsed.organizations = jobs.organizations(owner);
    if parsed.display_name.is_none() {
        parsed.display_name = structured_name;
    }
    mark_lowest_preference_primary(&mut parsed.emails, &email_preferences, |email| {
        &mut email.is_primary
    });
    mark_lowest_preference_primary(&mut parsed.phones, &phone_preferences, |phone| {
        &mut phone.is_primary
    });
    mark_lowest_preference_primary(&mut parsed.addresses, &address_preferences, |address| {
        &mut address.is_primary
    });
    Ok(parsed)
}

/// One parsed content line: uppercased name (group prefix retained on the wire
/// but stripped here), every parameter with all its values, and the raw value.
struct ContentLine {
    name: String,
    params: Vec<(String, Vec<String>)>,
    /// Where each parameter starts in the line, after its semicolon.
    param_starts: Vec<usize>,
    value: String,
    /// Set on a 2.1 card: 2.1 text has no backslash escapes, so a
    /// quoted-printable `=5C` is a backslash the user typed. On later versions
    /// the producer may have escaped the text before encoding it. A backslash
    /// that is not encoded still reads as an escape on every version, since
    /// importers write `\n` and `\,` on 2.1 cards too.
    encoded_backslash_is_literal: bool,
}

impl ContentLine {
    fn param(&self, key: &str) -> impl Iterator<Item = &str> {
        self.params
            .iter()
            .filter(move |(name, _)| name == key)
            .flat_map(|(_, values)| values.iter().map(String::as_str))
    }

    /// The parameters as `logical`, the line this was split from, spells them.
    fn raw_params<'a>(&'a self, logical: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        let ends = self
            .param_starts
            .iter()
            .skip(1)
            .copied()
            .chain([logical.len() - self.value.len()]);
        self.params
            .iter()
            .zip(self.param_starts.iter().zip(ends))
            .map(|((name, _), (start, end))| (name.as_str(), &logical[*start..end - 1]))
    }

    fn is_quoted_printable(&self) -> bool {
        self.param("ENCODING")
            .any(|value| value.eq_ignore_ascii_case("quoted-printable"))
    }

    fn text(&self, value: &str) -> String {
        if self.is_quoted_printable() {
            let literal = self.encoded_backslash_is_literal;
            let bytes = if literal {
                decode_quoted_printable(&unescape_text(value))
            } else {
                decode_quoted_printable(value)
            };
            // Quoted-printable text spells a line break =0D=0A.
            let finish = |decoded: &str| {
                if literal {
                    lf_line_breaks(decoded)
                } else {
                    lf_line_breaks(&unescape_text(decoded))
                }
            };
            let charset = self.param("CHARSET").next().unwrap_or_default();
            if charset.eq_ignore_ascii_case("iso-8859-1") {
                return finish(&bytes.into_iter().map(char::from).collect::<String>());
            }
            // Keep the field readable if the declared charset is unusable.
            // Importers also emit UTF-8 without declaring a charset.
            if let Ok(decoded) = std::str::from_utf8(&bytes) {
                return finish(decoded);
            }
        }
        unescape_text(value)
    }
}

fn decode_quoted_printable(value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    while let Some((&byte, rest)) = bytes.split_first() {
        if byte == b'='
            && let Some(hex) = rest.get(..2)
            && hex.iter().all(u8::is_ascii_hexdigit)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(octet) = u8::from_str_radix(hex, 16)
        {
            decoded.push(octet);
            bytes = &rest[2..];
        } else {
            decoded.push(byte);
            bytes = rest;
        }
    }
    decoded
}

/// The parameter a bare, uppercased token is a value of. The vCard 2.1 grammar
/// allows bare types only, but its own `SOUND;WAVE;BASE64:` example writes an
/// encoding bare as well. The encoding and value-location names are closed sets that share no word with the 2.1 types, so the token alone
/// says which parameter it means. `B` is a 3.0 encoding, where a bare token is
/// not allowed at all, and an `X-` token could extend any of the three: both
/// stay labels. An explicit `TYPE=` never reaches this.
fn bare_param_name(token: &str) -> &'static str {
    match token {
        "7BIT" | "8BIT" | "QUOTED-PRINTABLE" | "BASE64" => "ENCODING",
        "INLINE" | "URL" | "CONTENT-ID" | "CID" => "VALUE",
        _ => "TYPE",
    }
}

/// Split an unfolded logical line into name, parameters, and value.
///
/// Mirrors caldata's `ContentLineParser` quoted-parameter handling (which the
/// public API exposes only as a first-value-only `get_param`, insufficient for
/// multi-TYPE): a quoted parameter value may contain `:`/`;`/`,`, and a single
/// parameter may carry a comma-separated list of values. The property name's
/// group prefix (`item1.EMAIL`) is stripped so callers match on the bare name.
fn split_content_line(line: &str) -> Result<ContentLine, String> {
    let mut rest = line;
    let name_end = rest
        .find([';', ':'])
        .ok_or_else(|| "vCard content line is missing a name/value delimiter".to_string())?;
    let (raw_name, remainder) = rest.split_at(name_end);
    if raw_name.is_empty() {
        return Err("vCard content line is missing a property name".to_string());
    }
    let name = raw_name
        .rsplit_once('.')
        .map(|(_, name)| name)
        .unwrap_or(raw_name)
        .to_ascii_uppercase();
    rest = remainder;

    let mut params: Vec<(String, Vec<String>)> = Vec::new();
    let mut param_starts = Vec::new();
    while let Some(stripped) = rest.strip_prefix(';') {
        rest = stripped;
        param_starts.push(line.len() - rest.len());
        // vCard 2.1 allows a value with no `key=` (`EMAIL;WORK:...`), and
        // cards declaring a later version carry it too, so it is read on
        // every version. caldata's strict parser rejects it.
        let key_end = rest
            .find(['=', ';', ':'])
            .ok_or_else(|| "vCard parameter is missing a delimiter".to_string())?;
        let (key, has_value) = if rest.as_bytes()[key_end] == b'=' {
            let key = &rest[..key_end];
            rest = &rest[key_end + 1..];
            (key.to_ascii_uppercase(), true)
        } else {
            let key = &rest[..key_end];
            rest = &rest[key_end..];
            (key.to_ascii_uppercase(), false)
        };
        if key.is_empty() {
            return Err("vCard parameter is missing a key".to_string());
        }
        if !has_value {
            // Bare param: the token itself is the value.
            params.push((bare_param_name(&key).to_string(), vec![key]));
            continue;
        }
        let mut values = Vec::new();
        loop {
            if let Some(stripped) = rest.strip_prefix('"') {
                let (content, remainder) = stripped
                    .split_once('"')
                    .ok_or_else(|| "vCard parameter is missing a closing quote".to_string())?;
                values.push(unescape_param(content));
                rest = remainder;
            } else {
                let delim = rest
                    .find([';', ':', ','])
                    .ok_or_else(|| "vCard parameter value is missing a delimiter".to_string())?;
                let (content, remainder) = rest.split_at(delim);
                values.push(unescape_param(content));
                rest = remainder;
            }
            if let Some(stripped) = rest.strip_prefix(',') {
                rest = stripped;
            } else {
                break;
            }
        }
        if key == EXTENDED_TYPE_PARAM {
            let decoded = values
                .iter()
                .map(|value| String::from_utf8(percent_decode(value)?).ok())
                .collect::<Option<Vec<_>>>();
            if let Some(decoded) = decoded {
                params.push(("TYPE".to_string(), decoded));
                continue;
            }
        }
        params.push((key, values));
    }

    let value = rest
        .strip_prefix(':')
        .ok_or_else(|| "vCard content line is missing its value".to_string())?;
    Ok(ContentLine {
        name,
        params,
        param_starts,
        value: value.to_string(),
        encoded_backslash_is_literal: false,
    })
}

/// A line of a `version` card, or `None` for one that will not parse.
fn read_line(logical: &str, version: VCardVersion) -> Option<ContentLine> {
    let mut line = split_content_line(logical).ok()?;
    line.encoded_backslash_is_literal = line.is_quoted_printable() && version == VCardVersion::V21;
    Some(line)
}

fn address_from_adr(
    parts: &[String],
    params: &[(String, Vec<String>)],
    is_primary: bool,
) -> ContactAddress {
    // Components 0/1 are po-box and extended-address. The shared model has no
    // dedicated slots, so rather than silently merging them into the street (or
    // dropping them as the old code did), carry any non-empty po-box/extended
    // as leading entries of the ordered `street` vector. The street component
    // itself (index 2) may itself be `\n`-multilined.
    let mut street = Vec::new();
    for index in 0..=2 {
        if let Some(part) = parts.get(index).filter(|part| !part.is_empty()) {
            street.extend(part.split('\n').filter(|p| !p.is_empty()).map(String::from));
        }
    }
    ContactAddress {
        id: None,
        kind: type_from_params(params),
        formatted: None,
        street,
        locality: non_empty_part(parts.get(3)),
        region: non_empty_part(parts.get(4)),
        postal_code: non_empty_part(parts.get(5)),
        country: non_empty_part(parts.get(6)),
        is_primary,
    }
}

fn non_empty_part(value: Option<&String>) -> Option<String> {
    value.filter(|value| !value.is_empty()).cloned()
}

fn split_components(content: &ContentLine) -> Vec<String> {
    raw_components(&content.value)
        .into_iter()
        .map(|raw| content.text(raw))
        .collect()
}

/// Only wire separators divide components. A decoded =3B stays in the
/// component so an imported street or company name keeps its punctuation.
fn raw_components(value: &str) -> Vec<&str> {
    let mut components = Vec::new();
    let mut start = 0;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if ch == ';' && !escaped {
            components.push(&value[start..index]);
            start = index + 1;
        }
        escaped = ch == '\\' && !escaped;
    }
    components.push(&value[start..]);
    components
}

/// One logical content line and the physical lines the patch path re-emits.
struct LineGroup<'a> {
    logical: Cow<'a, str>,
    physical: Vec<&'a str>,
    /// Quoted-printable text whose last soft break has no continuation. A line
    /// written after this group would be read as that continuation.
    dangling: bool,
    /// The line is inside the card of an AGENT, not the contact's own.
    nested: bool,
    /// This AGENT line opens such a card, here or at the next BEGIN:VCARD.
    anchors_agent: bool,
    /// How many AGENT cards are open after this group.
    depth: usize,
}

impl LineGroup<'_> {
    fn push_verbatim(&self, out: &mut String) {
        for line in &self.physical {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
}

/// What a physical line means to the bounds of a card.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Begin,
    End,
    /// An AGENT with no value: the assistant's card starts on a later line.
    AgentAnchor,
    /// `AGENT:BEGIN:VCARD`.
    AgentBegin,
    Other,
}

/// `rest` is the lines after this one.
fn frame(line: &str, rest: &[&str]) -> Frame {
    let is_begin = |text: &str| text.trim_end().eq_ignore_ascii_case("BEGIN:VCARD");
    if is_begin(line) {
        return Frame::Begin;
    }
    if line.trim_end().eq_ignore_ascii_case("END:VCARD") {
        return Frame::End;
    }
    if !property_is(line, "AGENT") {
        return Frame::Other;
    }
    // The value goes on in a fold, as a 3.0 agent does: it is one escaped
    // line, wherever it is folded.
    let folded = rest
        .iter()
        .find(|next| !next.trim().is_empty())
        .is_some_and(|next| next.starts_with([' ', '\t']));
    match split_content_line(line) {
        Ok(agent) if !folded && is_begin(agent.value.trim_start()) => Frame::AgentBegin,
        Ok(agent) if !folded && agent.value.trim().is_empty() => Frame::AgentAnchor,
        _ => Frame::Other,
    }
}

/// The physical lines of a body, and which of them open and close the cards of
/// assistants.
///
/// vCard 2.1 writes an assistant as `AGENT:` followed by a whole card on the
/// lines after it. (3.0 escapes that card into one line, and 4.0 has none.) An
/// empty AGENT claims the next BEGIN:VCARD even when other lines stand between
/// them, which no version allows. It is tolerated so that who owns a line
/// depends only on lines an edit never removes: were the two required to be
/// adjacent, clearing the property between them would hand the lines after
/// them to the assistant. A BEGIN:VCARD no AGENT claims opens nothing.
struct Framing<'a> {
    lines: Vec<&'a str>,
    frames: Vec<Frame>,
    /// The line opens an assistant's card.
    opens: Vec<bool>,
    /// The empty AGENT line whose card a later line opens.
    anchors: Vec<bool>,
    /// After each line, how many more cards end than are opened.
    closings_after: Vec<isize>,
    last_text: Option<usize>,
}

impl<'a> Framing<'a> {
    fn new(source: &'a str) -> Self {
        let lines = source.lines().collect::<Vec<_>>();
        let frames = lines
            .iter()
            .enumerate()
            .map(|(index, line)| frame(line, &lines[index + 1..]))
            .collect::<Vec<_>>();
        let mut opens = vec![false; lines.len()];
        let mut anchors = vec![false; lines.len()];
        let mut pending = None;
        for (index, frame) in frames.iter().enumerate() {
            match frame {
                Frame::AgentAnchor => pending = Some(index),
                Frame::Begin => {
                    if let Some(anchor) = pending.take() {
                        anchors[anchor] = true;
                        opens[index] = true;
                    }
                }
                Frame::AgentBegin => {
                    anchors[index] = true;
                    opens[index] = true;
                    pending = None;
                }
                // An END:VCARD can be wrapped text, which an edit can remove,
                // so it does not end the claim.
                Frame::End | Frame::Other => {}
            }
        }
        let mut closings_after = vec![0; lines.len()];
        let mut closings = 0;
        for index in (0..lines.len()).rev() {
            closings_after[index] = closings;
            closings += isize::from(frames[index] == Frame::End) - isize::from(opens[index]);
        }
        let last_text = lines.iter().rposition(|line| !line.trim().is_empty());
        Self {
            lines,
            frames,
            opens,
            anchors,
            closings_after,
            last_text,
        }
    }

    /// Whether the line keeps its meaning after an unfinished soft break,
    /// inside `depth` assistants' cards. A value cut off after its soft break
    /// must not take the start of an assistant's card or the end of a card
    /// with it. Either can also be wrapped text. The start never is: read as
    /// text, it would hand the assistant's data to the contact. END:VCARD can
    /// be. In the contact's own card
    /// it is, unless nothing follows it. In an assistant's card it is while
    /// the lines after it can still end every open card, which holds for any
    /// well-formed one; a cut-off value there can still lose the end of the
    /// card when a later value holds the same wrapped text.
    fn is_structural(&self, index: usize, depth: usize) -> bool {
        if self.opens[index] || self.anchors[index] {
            return true;
        }
        self.frames[index] == Frame::End
            && if depth == 0 {
                self.last_text == Some(index)
            } else {
                self.closings_after[index] <= depth.cast_signed()
            }
    }
}

/// Unfold exactly one leading space or tab on an ordinary fold. A quoted-
/// printable soft break ends in '=' and may continue without indentation,
/// except into a line that bounds a card (`Framing::is_structural`).
fn logical_line_groups(source: &str) -> impl Iterator<Item = LineGroup<'_>> {
    let is_quoted_printable =
        |line: &str| split_content_line(line).is_ok_and(|line| line.is_quoted_printable());
    let framing = Framing::new(source);
    let mut index = 0;
    let mut depth = 0_usize;
    std::iter::from_fn(move || {
        let head_index = index;
        let head = *framing.lines.get(head_index)?;
        index += 1;
        let nested = depth > 0;
        if framing.opens[head_index] {
            depth += 1;
        } else if framing.frames[head_index] == Frame::End {
            depth = depth.saturating_sub(1);
        }
        let mut logical = Cow::Borrowed(head);
        let mut physical = vec![head];
        let mut quoted_printable = None;
        while let Some(&next) = framing.lines.get(index) {
            let soft_break = !next.is_empty()
                && logical.ends_with('=')
                && *quoted_printable.get_or_insert_with(|| is_quoted_printable(&logical))
                && !framing.is_structural(index, depth);
            if soft_break {
                logical.to_mut().pop();
                logical.to_mut().push_str(next);
            } else if let Some(fold) = next.strip_prefix([' ', '\t']) {
                if logical.is_empty() {
                    logical = Cow::Borrowed(next);
                } else {
                    logical.to_mut().push_str(fold);
                }
                // An ordinary fold may complete an encoding parameter.
                quoted_printable = None;
            } else if !next.is_empty() {
                break;
            }
            physical.push(next);
            index += 1;
        }
        let dangling = logical.ends_with('=')
            && quoted_printable.unwrap_or_else(|| is_quoted_printable(&logical));
        Some(LineGroup {
            logical,
            physical,
            dangling,
            nested,
            anchors_agent: framing.anchors[head_index],
            depth,
        })
    })
}

fn type_param(
    field: &'static str,
    kind: Option<&str>,
    version: VCardVersion,
) -> Result<String, VCardWriteError> {
    let mut params = String::new();
    // The model carries TYPE values as a comma-joined string (the parse path
    // joins multi-TYPE that way); split them back into per-value TYPE
    // parameters so every type round-trips.
    for value in kind
        .unwrap_or_default()
        .split(',')
        .filter(|value| !value.is_empty())
    {
        let encoded = param_value(field, value)?;
        params.push(';');
        match version {
            VCardVersion::V21 => params.push_str(&v21_type_param(value)),
            VCardVersion::V3 | VCardVersion::V4 => {
                params.push_str("TYPE=");
                params.push_str(&encoded);
            }
        }
    }
    Ok(params)
}

/// Collect every TYPE value across repeated `TYPE=` parameters and
/// comma-separated value lists, lowercased, joined with `,`. `PREF` is treated
/// as a preference marker (3.0 style) rather than a type and is dropped here.
fn type_from_params(params: &[(String, Vec<String>)]) -> Option<String> {
    let mut types = Vec::new();
    for (key, values) in params {
        if key == "TYPE" {
            for value in values {
                let lower = value.to_ascii_lowercase();
                if lower == "pref" {
                    continue;
                }
                if !lower.is_empty() && !types.contains(&lower) {
                    types.push(lower);
                }
            }
        }
    }
    if types.is_empty() {
        None
    } else {
        Some(types.join(","))
    }
}

fn has_type_primary(params: &[(String, Vec<String>)]) -> bool {
    params.iter().any(|(key, values)| {
        key == "TYPE"
            && values
                .iter()
                .any(|value| value.eq_ignore_ascii_case("PREF"))
    })
}

fn preference_ordinal(params: &[(String, Vec<String>)]) -> Option<u8> {
    params
        .iter()
        .filter(|(key, _)| key == "PREF")
        .flat_map(|(_, values)| values)
        .filter_map(|value| value.parse::<u8>().ok())
        .filter(|value| (1..=100).contains(value))
        .min()
}

fn mark_lowest_preference_primary<T>(
    items: &mut [T],
    preferences: &[Option<u8>],
    primary: impl Fn(&mut T) -> &mut bool,
) {
    let Some(lowest) = preferences.iter().flatten().min().copied() else {
        return;
    };
    for (item, preference) in items.iter_mut().zip(preferences) {
        if *preference == Some(lowest) {
            *primary(item) = true;
        }
    }
}

/// Which representation a PHOTO line belongs to. The reader projects from it
/// and a patch replaces by it, so a line a URL clear removes is exactly a
/// line the reader treats as a URL.
enum PhotoLane {
    /// A link. Empty for an explicit `VALUE=URI` line with no value: an
    /// empty link is no photo, so it contributes nothing to a read, but a URL
    /// clear or replacement still removes it.
    Url(String),
    /// Inline data or an opaque value. An inline patch owns both.
    Other,
}

fn photo_lane(value: &str, params: &[(String, Vec<String>)]) -> PhotoLane {
    // vCard 2.1 spells the marker URL, later versions URI.
    let is_uri_value = params.iter().any(|(key, values)| {
        key == "VALUE"
            && values
                .iter()
                .any(|v| v.eq_ignore_ascii_case("uri") || v.eq_ignore_ascii_case("url"))
    });
    // A URI value is not TEXT and carries no escapes, but cards written with
    // TEXT escaping (this crate's own writer once did it) are still in the
    // wild. Unescaping is lossless for a valid URI: a literal backslash is not
    // a URI character and must appear percent-encoded.
    let unescaped = unescape_text(value);
    // Schemes are case-insensitive (RFC 3986), so another producer's
    // `DATA:` is inline data and `HTTPS:` a URL, like their lowercase forms.
    // Precedence: a data: URI is inline. When VALUE=URI and a binary marker
    // both appear, the markers contradict each other and the value decides:
    // base64 holds no colon, so a value with one is a link (a one-letter
    // scheme included) and any other is inline bytes, which an inline clear
    // removes. Otherwise an explicit VALUE=URI is a URL, and so is a value
    // that reads as a URI, even under a binary marker: it cannot be base64,
    // and a user expects the link rather than a photo that failed to load. An
    // http(s) value that is not a well-formed URI is a link only when no
    // binary marker says otherwise.
    if data_uri_rest(&unescaped).is_some() {
        return PhotoLane::Other;
    }
    let binary = has_inline_photo_encoding(params);
    if is_uri_value && binary {
        return if unescaped.contains(':') {
            PhotoLane::Url(unescaped)
        } else {
            PhotoLane::Other
        };
    }
    if is_uri_value {
        return PhotoLane::Url(unescaped);
    }
    let http = strip_scheme(&unescaped, "http://").is_some()
        || strip_scheme(&unescaped, "https://").is_some();
    if is_bare_uri(&unescaped) || (http && !binary) {
        return PhotoLane::Url(unescaped);
    }
    PhotoLane::Other
}

/// A PHOTO value with no VALUE parameter that still reads as a URI. RFC 6350
/// makes PHOTO URI-valued by default, so a 4.0 `PHOTO:ftp://...` or
/// `PHOTO:content://...` is a link; 3.0 (RFC 2426) defaults to binary, but a
/// colon cannot occur in base64, so a bare scheme-led value on a 3.0 card is
/// a link too, and an Outlook user expects to see it as one rather than as a
/// photo that failed to load. The rule needs an RFC 3986 scheme of two or more
/// characters (a single letter is a Windows drive, `C:\...`), something after
/// the colon, and no whitespace or control anywhere, which a URI cannot hold:
/// `http: image unavailable` stays opaque.
fn is_bare_uri(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    scheme.len() >= 2
        && chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !rest.is_empty()
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

fn inline_photo(value: &str, params: &[(String, Vec<String>)]) -> Option<ContactPhoto> {
    // data: URI form (RFC 2397), the 4.0 inline form and the 3.0 URI-valued
    // one: PHOTO:data:image/png;base64,<...>. Read from the same unescaped
    // value `photo_url` classifies, which is lossless here: neither base64
    // nor a percent-encoded URI holds a backslash.
    let unescaped = unescape_text(value);
    if let Some(rest) = data_uri_rest(&unescaped) {
        let (meta, payload) = rest.split_once(',')?;
        let mut parts = meta.split(';').collect::<Vec<_>>();
        // The marker is one final bare `base64`, before any decoding; a
        // `base64=x` is an ordinary parameter.
        let base64 = parts.len() > 1
            && parts
                .last()
                .is_some_and(|part| part.eq_ignore_ascii_case("base64"));
        if base64 {
            parts.pop();
        }
        let mut data = percent_decode(payload)?;
        if base64 {
            data.retain(|byte| !byte.is_ascii_whitespace());
            data = base64::engine::general_purpose::STANDARD
                .decode(&data)
                .ok()?;
        }
        return Some(ContactPhoto {
            data,
            media_type: data_uri_media_type(&parts),
        });
    }
    // 3.0 inline form: PHOTO;ENCODING=b;TYPE=PNG:<base64>
    if !has_inline_photo_encoding(params) {
        return None;
    }
    let compact = value.split_whitespace().collect::<String>();
    let data = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .ok()
        // An empty payload is no picture: it must not replace a usable photo
        // an earlier PHOTO line carried.
        .filter(|data| !data.is_empty())?;
    Some(ContactPhoto {
        data,
        media_type: photo_media_type(params),
    })
}

fn has_inline_photo_encoding(params: &[(String, Vec<String>)]) -> bool {
    // Every value counts, so `VALUE=URI,BINARY` and `VALUE=BINARY,URI` are the
    // same conflicting line rather than two lanes picked by parameter order.
    params.iter().any(|(key, values)| {
        values.iter().any(|value| {
            (key == "ENCODING"
                && (value.eq_ignore_ascii_case("b") || value.eq_ignore_ascii_case("BASE64")))
                || (key == "VALUE" && value.eq_ignore_ascii_case("BINARY"))
        })
    })
}

/// The media type of a data: URI, from its `;`-split metadata with the
/// base64 marker removed. Each component is percent-decoded once, after the
/// split, so an encoded `;` or `=` stays inside its value. The result is kept
/// only when `photo_media` accepts it, so it can be written back; malformed
/// or unwritable metadata reports no media type while the bytes survive.
fn data_uri_media_type(parts: &[&str]) -> Option<String> {
    let decode = |part: &str| String::from_utf8(percent_decode(part)?).ok();
    let (essence, params) = parts.split_first()?;
    let mut media_type = if essence.is_empty() {
        // RFC 2397: an omitted essence with parameters is text/plain; with
        // none at all the producer declared nothing.
        if params.is_empty() {
            return None;
        }
        "text/plain".to_string()
    } else {
        decode(essence)?
    };
    if !media_type.contains('/') {
        return None;
    }
    for param in params {
        let (name, value) = param.split_once('=')?;
        let (name, value) = (decode(name)?, decode(value)?);
        // Validated as a field before composing, so a decoded `name=x;y`
        // cannot read back as two parameters.
        if !is_token(&name) || name.contains(['*', '\'', '%']) {
            return None;
        }
        media_type.push(';');
        media_type.push_str(&name);
        media_type.push('=');
        if is_token(&value) {
            media_type.push_str(&value);
        } else {
            media_type.push('"');
            for ch in value.chars() {
                if matches!(ch, '"' | '\\') {
                    media_type.push('\\');
                }
                media_type.push(ch);
            }
            media_type.push('"');
        }
    }
    matches!(photo_media(&media_type), Ok(PhotoMedia::Full { .. })).then_some(media_type)
}

/// The media type of a 3.0 binary PHOTO. A `MEDIATYPE` (a 4.0 parameter some
/// producers put on 3.0 cards) wins when it is a writable full type;
/// otherwise the RFC 2426 `TYPE` hint, when writable. Neither leaves the
/// bytes with no media type rather than one an explicit re-save refuses.
fn photo_media_type(params: &[(String, Vec<String>)]) -> Option<String> {
    let first = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, values)| values.first())
            .filter(|value| !value.is_empty())
    };
    first("MEDIATYPE")
        .filter(|value| matches!(photo_media(value), Ok(PhotoMedia::Full { .. })))
        .or_else(|| first("TYPE").filter(|value| photo_media(value).is_ok()))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test shims: the production writers are fallible (a control character
    /// is refused); these shadow them for tests that feed writable input.
    fn vcard_from_create(contact: &ContactCreate, uid: &str) -> String {
        super::vcard_from_create(contact, uid).expect("writable contact")
    }

    /// The source when the patch changes nothing.
    fn vcard_from_patch(current: &ContactCard, source: &str, patch: &ContactPatch) -> String {
        super::vcard_from_patch(current, source, patch)
            .expect("writable patch")
            .unwrap_or_else(|| source.to_string())
    }

    /// Test shim: the production projector is fallible (malformed bodies
    /// degrade to a per-resource skip); these tests feed well-formed input and
    /// expect a successful projection.
    fn parse_contact(
        uri: String,
        address_book_id: Option<AddressBookId>,
        etag: Option<String>,
        data: &str,
    ) -> ContactCard {
        contact_from_vcard(uri, address_book_id, etag, data).expect("valid vCard projects")
    }

    /// The rows as a caller builds them. A read adds ids.
    fn bare_emails(card: &ContactCard) -> Vec<ContactEmail> {
        let mut emails = card.emails.clone();
        for email in &mut emails {
            assert!(email.id.take().is_some());
        }
        emails
    }

    #[test]
    fn contact_from_vcard_reads_common_fields() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            Some("etag".to_string()),
            "BEGIN:VCARD\r\nFN:Ada Lovelace\r\nEMAIL;TYPE=work;PREF=1:ADA@EXAMPLE.COM\r\nTEL;TYPE=mobile:+123\r\nORG:Analytical Engines\r\nTITLE:Programmer\r\nNOTE:hello\\nworld\r\nPHOTO;VALUE=URI:https://example.test/a.jpg\r\nEND:VCARD\r\n",
        );

        assert_eq!(contact.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(contact.emails[0].kind.as_deref(), Some("work"));
        assert!(contact.emails[0].is_primary);
        assert_eq!(contact.phones[0].kind.as_deref(), Some("mobile"));
        assert_eq!(
            contact.organizations[0].title.as_deref(),
            Some("Programmer")
        );
        assert_eq!(
            contact.notes.as_ref().map(|note| note.text.as_str()),
            Some("hello\nworld")
        );
        assert_eq!(
            contact.photo_url.as_deref(),
            Some("https://example.test/a.jpg")
        );
        assert_eq!(contact.photo, ContactPhotoState::Absent);
    }

    #[test]
    fn quoted_printable_projects_personal_and_directory_text() {
        let source = concat!(
            "BEGIN:VCARD\r\nVERSION:2.1\r\n",
            "FN;encoding=\"quoted-printable\":=4Aane=20J=C3=B6=\r\n",
            "rg\r\n",
            "EMAIL;WORK;ENCODING=QUOTED-PRINTABLE:jane=40example.test\r\n",
            "ORG;ENCODING=QUOTED-PRINTABLE:Field=3BOffice;Res=65arch\r\n",
            "TITLE;ENCODING=QUOTED-PRINTABLE:Anal=79st\r\n",
            "ADR;CHARSET=ISO-8859-1;ENCODING=QUOTED-PRINTABLE:;;Rue=3B=20d'=E9t=E9;Paris;;;;\r\n",
            "NOTE;ENCODING=QUOTED-PRINTABLE:First=0D=0A=\r\n",
            "  Second=3D=ZZ\r\nEND:VCARD\r\n",
        );
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        assert_eq!(contact.display_name.as_deref(), Some("Jane J\u{f6}rg"));
        assert_eq!(contact.emails[0].value, "jane@example.test");
        assert_eq!(contact.emails[0].kind.as_deref(), Some("work"));
        assert_eq!(contact.addresses[0].street, ["Rue; d'\u{e9}t\u{e9}"]);
        assert_eq!(contact.addresses[0].locality.as_deref(), Some("Paris"));
        assert_eq!(
            contact.notes.as_ref().map(|note| note.text.as_str()),
            Some("First\n  Second==ZZ")
        );

        let directory = directory_from_vcard(source).unwrap().unwrap();
        assert_eq!(directory.display_name, contact.display_name);
        assert_eq!(directory.email, "jane@example.test");
        assert_eq!(directory.company.as_deref(), Some("Field;Office"));
        assert_eq!(directory.department.as_deref(), Some("Research"));
        assert_eq!(directory.title.as_deref(), Some("Analyst"));
    }

    #[test]
    fn quoted_printable_patch_removes_only_the_replaced_value_and_its_wrap() {
        let name = "N;ENCODING=QUOTED-PRINTABLE:Doe;=4Aane;;;\r\n";
        let note = "NOTE;ENCODING=QUOTED-PRINTABLE:Old=\r\nTEL:old note content\r\n";
        let source = format!(
            "BEGIN:VCARD\r\nVERSION:2.1\r\n{name}{note}EMAIL:jane=40example.test\r\nEND:VCARD\r\n"
        );
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        assert_eq!(current.display_name.as_deref(), Some("Jane Doe"));
        assert_eq!(current.emails[0].value, "jane=40example.test");

        let preserve = vcard_from_patch(&current, &source, &ContactPatch::default());
        assert!(preserve.contains(note));
        let updated = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote {
                        id: current.notes.as_ref().unwrap().id.clone(),
                        text: "New".into(),
                    },
                )),
                ..Default::default()
            },
        );
        assert!(updated.contains(name));
        assert!(!updated.contains("TEL:"));
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &updated);
        assert_eq!(
            contact.notes.as_ref().map(|note| note.text.as_str()),
            Some("New")
        );
        assert!(contact.phones.is_empty());
    }

    #[test]
    fn bare_encoding_markers_decode_on_every_version() {
        for version in ["VERSION:2.1\r\n", "VERSION:3.0\r\n", "VERSION:4.0\r\n", ""] {
            // The unindented continuation has no delimiter, so a reader that
            // misses the soft break fails the whole card on it.
            let source = format!(
                concat!(
                    "BEGIN:VCARD\r\n{}FN;Quoted-Printable:=4Aane=20=\r\nDoe\r\n",
                    "EMAIL;WORK;QUOTED-PRINTABLE;PREF:jane=40example.test\r\n",
                    "TEL;HOME;8BIT:+1\r\n",
                    "ORG;QUOTED-PRINTABLE:Field=3BOffice;Res=65arch\r\n",
                    "NOTE;TYPE=QUOTED-PRINTABLE:a=3Db\r\nEND:VCARD\r\n",
                ),
                version
            );
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.display_name.as_deref(), Some("Jane Doe"));
            assert_eq!(contact.emails[0].value, "jane@example.test");
            assert_eq!(contact.emails[0].kind.as_deref(), Some("work"));
            assert!(contact.emails[0].is_primary);
            assert_eq!(contact.phones[0].kind.as_deref(), Some("home"));
            // An explicit TYPE is a label, whatever word it holds.
            assert_eq!(
                contact.notes.as_ref().map(|note| note.text.as_str()),
                Some("a=3Db")
            );

            let directory = directory_from_vcard(&source).unwrap().unwrap();
            assert_eq!(directory.email, "jane@example.test");
            assert_eq!(directory.company.as_deref(), Some("Field;Office"));
            assert_eq!(directory.department.as_deref(), Some("Research"));

            let updated = vcard_from_patch(
                &contact,
                &source,
                &ContactPatch {
                    emails: Some(contact.emails.clone()),
                    ..Default::default()
                },
            );
            assert!(!updated.contains("TYPE=quoted-printable"), "{updated}");
            let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &updated);
            assert_eq!(reread.emails, contact.emails);
        }
    }

    #[test]
    fn bare_tokens_outside_the_encoding_and_value_names_stay_labels() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\r\nEMAIL;TYPE=URL;B;X-FOO:a@example.test\r\nPHOTO;TYPE=BASE64:AQID\r\nEND:VCARD\r\n",
        );
        assert_eq!(contact.emails[0].kind.as_deref(), Some("url,b,x-foo"));
        assert_eq!(contact.photo, ContactPhotoState::Unavailable);
    }

    #[test]
    fn bare_photo_markers_pick_the_lane_and_leave_the_media_type() {
        let clear_url = ContactPatch {
            photo_url: Some(None),
            ..Default::default()
        };
        let clear_inline = ContactPatch {
            photo: Some(None),
            ..Default::default()
        };
        let card = |photo: &str| {
            format!("BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Ada\r\n{photo}\r\nEND:VCARD\r\n")
        };
        let inline = |media_type: Option<&str>| {
            ContactPhotoState::Present(ContactPhoto {
                data: vec![1, 2, 3],
                media_type: media_type.map(str::to_string),
            })
        };
        // (line, inline photo, url, whether a URL clear owns the line)
        for (line, photo, url, url_lane) in [
            ("PHOTO;BaSe64;JPEG:AQID", inline(Some("JPEG")), None, false),
            (
                "PHOTO;JPEG;BASE64:AQ\r\n ID\r\n",
                inline(Some("JPEG")),
                None,
                false,
            ),
            (
                "PHOTO;INLINE;BASE64;JPEG:AQID",
                inline(Some("JPEG")),
                None,
                false,
            ),
            ("PHOTO;URL;BASE64:AQID", inline(None), None, false),
            ("PHOTO;VALUE=BINARY,URL:AQID", inline(None), None, false),
            (
                "PHOTO;INLINE:AQID",
                ContactPhotoState::Unavailable,
                None,
                false,
            ),
            (
                "PHOTO;BASE64;URL:x:p",
                ContactPhotoState::Absent,
                Some("x:p"),
                true,
            ),
            (
                "PHOTO;URL:p.jpg",
                ContactPhotoState::Absent,
                Some("p.jpg"),
                true,
            ),
            (
                "PHOTO;VALUE=URL:p.jpg",
                ContactPhotoState::Absent,
                Some("p.jpg"),
                true,
            ),
            ("PHOTO;URL:", ContactPhotoState::Absent, None, true),
        ] {
            let source = card(line);
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.photo, photo, "{line}");
            assert_eq!(contact.photo_url.as_deref(), url, "{line}");
            let after_url = vcard_from_patch(&contact, &source, &clear_url);
            assert_eq!(after_url.contains("PHOTO"), !url_lane, "{line}");
            let after_inline = vcard_from_patch(&contact, &source, &clear_inline);
            assert_eq!(after_inline.contains("PHOTO"), url_lane, "{line}");
        }

        // A malformed link under a binary marker does not hide a good one.
        let source = card(
            "PHOTO;VALUE=URL:https://x.test/good.png\r\nPHOTO;BASE64:https:// image unavailable",
        );
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        assert_eq!(
            contact.photo_url.as_deref(),
            Some("https://x.test/good.png")
        );
    }

    /// A note cut off after its soft break keeps neither the end of the card
    /// nor a property written by a later edit.
    #[test]
    fn unfinished_soft_break_takes_neither_the_terminator_nor_an_edit() {
        for marker in ["QUOTED-PRINTABLE", "ENCODING=QUOTED-PRINTABLE"] {
            for end in ["END:VCARD\r\n", "\r\nend:vcard \r\n\r\n", ""] {
                let note = format!("NOTE;{marker}:unfinished=\r\n");
                let source = format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane\r\n{note}{end}");
                let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
                assert_eq!(
                    current.notes.as_ref().map(|note| note.text.as_str()),
                    Some("unfinished=")
                );

                let email = ContactEmail {
                    id: None,
                    value: "jane@example.test".to_string(),
                    kind: None,
                    is_primary: false,
                };
                let edited = vcard_from_patch(
                    &current,
                    &source,
                    &ContactPatch {
                        emails: Some(vec![email.clone()]),
                        ..Default::default()
                    },
                );
                assert!(edited.contains(&note), "{edited}");
                let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &edited);
                assert_eq!(
                    reread.notes.as_ref().map(|note| note.text.as_str()),
                    Some("unfinished=")
                );
                assert_eq!(bare_emails(&reread), std::slice::from_ref(&email));
                assert!(directory_from_vcard(&edited).unwrap().is_some());

                let cleared = vcard_from_patch(
                    &reread,
                    &edited,
                    &ContactPatch {
                        notes: reread
                            .notes
                            .as_ref()
                            .and_then(|note| note.id.clone())
                            .map(bifrost_types::ContactNoteEdit::Clear),
                        ..Default::default()
                    },
                );
                let last = parse_contact("/ab/1.vcf".to_string(), None, None, &cleared);
                assert_eq!(last.notes, None);
                assert_eq!(bare_emails(&last), [email]);
                assert_eq!(
                    cleared.to_ascii_uppercase().matches("END:VCARD").count(),
                    usize::from(!end.is_empty()),
                    "{cleared}"
                );
            }
        }
    }

    #[test]
    fn end_text_wrapped_inside_a_note_is_a_continuation() {
        let note = "NOTE;QUOTED-PRINTABLE:literal =\r\nEND:VCARD\r\n";
        let source = format!(
            "BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Jane\r\n{note}EMAIL:jane@example.test\r\nEND:VCARD\r\n"
        );
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        assert_eq!(
            contact.notes.as_ref().map(|note| note.text.as_str()),
            Some("literal END:VCARD")
        );
        let cleared = vcard_from_patch(
            &contact,
            &source,
            &ContactPatch {
                notes: contact
                    .notes
                    .as_ref()
                    .and_then(|note| note.id.clone())
                    .map(bifrost_types::ContactNoteEdit::Clear),
                ..Default::default()
            },
        );
        assert_eq!(cleared, source.replace(note, ""));
    }

    /// A TITLE on a card without an ORG is shown, and writing it back invents
    /// no empty ORG line.
    #[test]
    fn a_standalone_title_survives_read_and_write() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nTITLE:Programmer\r\nEND:VCARD\r\n",
        );

        assert_eq!(
            contact.organizations[0].title.as_deref(),
            Some("Programmer"),
            "a title with no ORG is still a title the card carries"
        );
        assert_eq!(contact.organizations[0].company, "");

        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nTITLE:Programmer\r\nEND:VCARD\r\n";
        let written = vcard_from_patch(
            &contact,
            source,
            &ContactPatch {
                organizations: Some(contact.organizations.clone()),
                ..ContactPatch::default()
            },
        );
        assert!(written.contains("TITLE:Programmer"), "{written}");
        assert!(
            !written.lines().any(|line| line.trim_end() == "ORG:"),
            "a title-only organization must not invent an empty ORG line: {written}"
        );
    }

    #[test]
    fn standalone_titles_stay_separate_from_named_organizations() {
        let source = concat!(
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\n",
            "ORG:Acme\r\nTITLE:Engineer\r\nTITLE:Independent researcher\r\n",
            "ORG:Society\r\nother.TITLE:Lecturer\r\nother.TITLE:Author\r\nEND:VCARD\r\n"
        );
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let organizations = current
            .organizations
            .iter()
            .map(|org| (org.company.as_str(), org.title.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            organizations,
            vec![
                ("Acme", Some("Engineer")),
                ("", Some("Independent researcher")),
                ("Society", None),
                ("", Some("Lecturer")),
                ("", Some("Author")),
            ]
        );

        let written = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                organizations: Some(current.organizations.clone()),
                ..ContactPatch::default()
            },
        );
        let reparsed = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
        assert_eq!(reparsed.organizations, current.organizations);
    }

    #[test]
    fn contact_from_vcard_reads_inline_photo_data() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            None,
            "BEGIN:VCARD\r\nFN:Ada Lovelace\r\nPHOTO;ENCODING=b;TYPE=JPEG:AQIDBA==\r\nEND:VCARD\r\n",
        );

        let photo = contact.photo.photo().expect("inline photo");
        assert_eq!(photo.data, vec![1, 2, 3, 4]);
        assert_eq!(photo.media_type.as_deref(), Some("JPEG"));
        assert!(contact.photo_url.is_none());
    }

    #[test]
    fn contact_from_vcard_reads_v4_data_uri_photo() {
        // The 4.0 inline form is a data: URI value; the old http(s)-only
        // is_url check dropped it. base64 of [1,2,3,4] is AQIDBA==.
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nPHOTO:data:image/png;base64,AQIDBA==\r\nEND:VCARD\r\n",
        );

        let photo = contact.photo.photo().expect("inline data: photo");
        assert_eq!(photo.data, vec![1, 2, 3, 4]);
        assert_eq!(photo.media_type.as_deref(), Some("image/png"));
        assert!(contact.photo_url.is_none());
    }

    #[test]
    fn malformed_inline_photo_preserves_last_decoded_photo() {
        for (version, photos, media_type) in [
            (
                "3.0",
                "PHOTO;ENCODING=b;TYPE=JPEG:AQ==\r\nPHOTO;ENCODING=b;TYPE=PNG:Ag==\r\nPHOTO;ENCODING=b:!\r\n",
                "PNG",
            ),
            (
                "4.0",
                "PHOTO:data:image/jpeg;base64,AQ==\r\nPHOTO:data:image/png;base64,Ag==\r\nPHOTO:data:image/png;base64,!\r\n",
                "image/png",
            ),
        ] {
            let source =
                format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{photos}END:VCARD\r\n");
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            let photo = contact.photo.photo().expect("last decodable inline photo");
            assert_eq!(photo.data, vec![2]);
            assert_eq!(photo.media_type.as_deref(), Some(media_type));
        }
    }

    /// A PHOTO that cannot be decoded, with no decodable one beside it, is a
    /// photo this read could not see, not a card without one; a URL beside
    /// it stays independent.
    #[test]
    fn an_undecodable_inline_photo_alone_is_unavailable_not_absent() {
        for photos in [
            "PHOTO;ENCODING=b:!\r\n",
            "PHOTO;ENCODING=b:!\r\nPHOTO;VALUE=uri:https://example.test/a.jpg\r\n",
        ] {
            let source = format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\n{photos}END:VCARD\r\n");
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.photo, ContactPhotoState::Unavailable, "{photos}");
        }
    }

    #[test]
    fn vcard_from_create_escapes_text_fields() {
        let contact = ContactCreate {
            display_name: Some("Ada, Countess".to_string()),
            notes: Some(bifrost_types::ContactNote::new("line 1\r\nline 2\rline 3")),
            ..ContactCreate::default()
        };
        let data = vcard_from_create(&contact, "id-1");
        assert!(data.contains("FN:Ada\\, Countess"));
        assert!(data.contains("NOTE:line 1\\nline 2\\nline 3"));
    }

    #[test]
    fn vcard_from_create_emits_structured_name() {
        // N is mandatory in 3.0 and expected even on a 4.0 card; the create
        // path must emit it (the old path wrote only FN).
        let contact = ContactCreate {
            display_name: Some("Ada Lovelace".to_string()),
            ..ContactCreate::default()
        };
        let data = vcard_from_create(&contact, "id-1");
        assert!(data.contains("N:Ada Lovelace;;;;"));
    }

    #[test]
    fn vcard_from_create_writes_postal_addresses() {
        let contact = ContactCreate {
            addresses: vec![ContactAddress {
                id: None,
                kind: Some("home".to_string()),
                formatted: None,
                street: vec!["1 Example St".to_string(), "Unit 2".to_string()],
                locality: Some("London".to_string()),
                region: Some("England".to_string()),
                postal_code: Some("N1".to_string()),
                country: Some("UK".to_string()),
                is_primary: true,
            }],
            ..ContactCreate::default()
        };
        let data = vcard_from_create(&contact, "id-1");

        assert!(data.contains("ADR;TYPE=home;PREF=1:;;1 Example St\\nUnit 2;London;England;N1;UK"));
    }

    #[test]
    fn vcard_from_create_always_emits_fn() {
        let data = vcard_from_create(&ContactCreate::default(), "id-1");
        assert!(data.contains("\r\nFN:\r\n"));
    }

    #[test]
    fn contact_from_vcard_uses_structured_name_when_fn_absent() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            None,
            "BEGIN:VCARD\r\nN:Lovelace;Ada;Byron;Countess;\r\nEMAIL;WORK;PREF:ada@example.test\r\nADR;TYPE=home;PREF=1:;;1 Example St\\nUnit 2;London;England;N1;UK\r\nORG:Acme\\;R&D;Lab\r\nEND:VCARD\r\n",
        );

        assert_eq!(
            contact.display_name.as_deref(),
            Some("Countess Ada Byron Lovelace")
        );
        // EMAIL;WORK;PREF uses vCard 2.1 bare parameters: WORK is a bare
        // TYPE value, PREF marks preference.
        assert_eq!(contact.emails[0].kind.as_deref(), Some("work"));
        assert!(contact.emails[0].is_primary);
        assert_eq!(contact.addresses[0].kind.as_deref(), Some("home"));
        assert_eq!(contact.addresses[0].street, vec!["1 Example St", "Unit 2"]);
        assert_eq!(contact.addresses[0].locality.as_deref(), Some("London"));
        assert!(contact.addresses[0].is_primary);
        assert_eq!(contact.organizations[0].company, "Acme;R&D");
        assert_eq!(contact.organizations[0].units, ["Lab"]);
    }

    #[test]
    fn org_structure_round_trips() {
        // ORG `;`-structure is preserved (not flattened to a space-joined
        // blob), and re-serializing reconstructs the component layout.
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\r\nORG:Acme;R&D;Lab\r\nEND:VCARD\r\n",
        );
        assert_eq!(contact.organizations[0].company, "Acme");
        assert_eq!(contact.organizations[0].units, ["R&D", "Lab"]);

        let mut lines = LineWriter::new(VCardVersion::V4);
        append_organizations(&mut lines, Some(&contact.organizations)).expect("writable");
        assert_eq!(lines.out, "ORG:Acme;R&D;Lab\r\n");
    }

    #[test]
    fn unknown_escapes_are_preserved() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\\x\r\nEND:VCARD\r\n",
        );

        assert_eq!(contact.display_name.as_deref(), Some("Ada\\x"));
    }

    #[test]
    fn quoted_parameter_with_colon_and_semicolon_parses() {
        // A quoted TYPE containing `:`/`;`/`,` must not be mis-split on the
        // first `:` (the old parser bug).
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\r\nEMAIL;TYPE=\"work:main;x,y\":ada@example.test\r\nEND:VCARD\r\n",
        );

        assert_eq!(contact.emails[0].value, "ada@example.test");
        // The quoted value is one TYPE token; comma-splitting does not apply
        // inside a quoted string, so it survives intact (lowercased).
        assert_eq!(contact.emails[0].kind.as_deref(), Some("work:main;x,y"));
    }

    #[test]
    fn multi_type_round_trips() {
        // Both the 4.0 repeated-parameter form and the 3.0 comma-list form
        // must keep every TYPE value, and re-serialize them all.
        let repeated = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nTEL;TYPE=cell;TYPE=voice:+1\r\nEND:VCARD\r\n",
        );
        assert_eq!(repeated.phones[0].kind.as_deref(), Some("cell,voice"));

        let comma = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nTEL;TYPE=HOME,WORK:+1\r\nEND:VCARD\r\n",
        );
        assert_eq!(comma.phones[0].kind.as_deref(), Some("home,work"));

        let mut lines = LineWriter::new(VCardVersion::V4);
        append_list(&mut lines, Some(&repeated.phones)).expect("writable");
        assert_eq!(lines.out, "TEL;TYPE=cell;TYPE=voice:+1\r\n");
    }

    #[test]
    fn bare_params_collect_multiple_types() {
        // Several bare vCard 2.1 types can share a line, on a card declaring
        // any version; each becomes a TYPE value and all of them survive.
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEMAIL;INTERNET;HOME:ada@example.test\r\nEND:VCARD\r\n",
        );

        assert_eq!(contact.emails[0].kind.as_deref(), Some("internet,home"));
        assert!(!contact.emails[0].is_primary);
    }

    #[test]
    fn only_pref_one_maps_to_primary() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nEMAIL;PREF=2:second@example.test\r\nEMAIL;PREF=1:first@example.test\r\nEND:VCARD\r\n",
        );

        assert!(!contact.emails[0].is_primary);
        assert!(contact.emails[1].is_primary);
    }

    #[test]
    fn lowest_pref_ordinal_is_primary_when_pref_one_is_absent() {
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nEMAIL;PREF=3:third@example.test\r\nEMAIL;PREF=2:second@example.test\r\nTEL;PREF=3:+3\r\nTEL;PREF=2:+2\r\nADR;PREF=3:;;Third;;;;\r\nADR;PREF=2:;;Second;;;;\r\nEND:VCARD\r\n",
        );

        assert!(!contact.emails[0].is_primary);
        assert!(contact.emails[1].is_primary);
        assert!(!contact.phones[0].is_primary);
        assert!(contact.phones[1].is_primary);
        assert!(!contact.addresses[0].is_primary);
        assert!(contact.addresses[1].is_primary);
    }

    #[test]
    fn parameter_values_use_rfc6868_caret_encoding() {
        assert_eq!(escape_param("Ada \"Ace\" ^ Team"), "Ada ^'Ace^' ^^ Team");
        assert_eq!(escape_param("one\r\ntwo"), "one^ntwo");
    }

    #[test]
    fn parameter_values_round_trip_through_rfc6868_decoding() {
        // Writing carets a reader keeps verbatim would surface `^'` in a
        // TYPE label; the decode is what makes the encoding lossless.
        for value in ["Ada \"Ace\" ^ Team", "one\ntwo", "plain"] {
            assert_eq!(unescape_param(&escape_param(value)), value);
        }
        // A lone caret from a pre-RFC-6868 producer is literal.
        assert_eq!(unescape_param("50^ off"), "50^ off");

        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nEMAIL;TYPE=^'work^':ada@example.test\r\nEND:VCARD\r\n",
        );
        assert_eq!(contact.emails[0].kind.as_deref(), Some("\"work\""));
    }

    #[test]
    fn detect_version_reads_version_line_and_defaults_to_v4() {
        assert_eq!(
            detect_version("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nEND:VCARD\r\n"),
            VCardVersion::V3
        );
        assert_eq!(
            detect_version("BEGIN:VCARD\r\nVERSION:4.0\r\nFN:A\r\nEND:VCARD\r\n"),
            VCardVersion::V4
        );
        assert_eq!(
            detect_version("BEGIN:VCARD\r\nVERSION:2.1\r\nN:A\r\nEND:VCARD\r\n"),
            VCardVersion::V21
        );
        // No VERSION line: default to 4.0, matching the create path.
        assert_eq!(
            detect_version("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
            VCardVersion::V4
        );
    }

    #[test]
    fn photo_value_uri_accepts_non_http_uri() {
        // A VALUE=URI PHOTO with a non-http scheme is still a URL
        // reference, not inline data.
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\r\nPHOTO;VALUE=URI:content://photos/1\r\nEND:VCARD\r\n",
        );

        assert_eq!(contact.photo_url.as_deref(), Some("content://photos/1"));
        assert_eq!(contact.photo, ContactPhotoState::Absent);
    }

    #[test]
    fn photo_without_value_param_is_a_url_when_it_reads_as_one() {
        let read = |version: &str, photo: &str| {
            parse_contact(
                "/ab/1.vcf".to_string(),
                None,
                None,
                &format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{photo}\r\nEND:VCARD\r\n"),
            )
        };
        // RFC 6350 makes PHOTO URI-valued by default; a scheme-led 3.0 value
        // cannot be base64 either.
        for version in ["4.0", "3.0"] {
            for (line, url) in [
                ("PHOTO:ftp://example.test/a.png", "ftp://example.test/a.png"),
                ("PHOTO:content://photos/1", "content://photos/1"),
                // A binary marker does not make a link base64.
                (
                    "PHOTO;ENCODING=b:https://x.test/a.png",
                    "https://x.test/a.png",
                ),
                ("PHOTO;BASE64:https://x.test/a.png", "https://x.test/a.png"),
                (
                    "PHOTO;VALUE=BINARY:https://x.test/a.png",
                    "https://x.test/a.png",
                ),
                (
                    "PHOTO:https://x.test/an image.png",
                    "https://x.test/an image.png",
                ),
            ] {
                let contact = read(version, line);
                assert_eq!(contact.photo_url.as_deref(), Some(url), "{version} {line}");
                assert_eq!(contact.photo, ContactPhotoState::Absent);
            }
            // Not URIs: a drive letter, whitespace, nothing after the colon.
            // Under a binary marker an http prefix alone is not enough.
            for line in [
                "PHOTO:C:/Photos/ada.jpg",
                "PHOTO:http: image unavailable",
                "PHOTO:ftp:",
                "PHOTO;ENCODING=b:https://x.test/an image.png",
                "PHOTO;BASE64:https://x.test/an image.png",
            ] {
                let contact = read(version, line);
                assert_eq!(contact.photo_url, None, "{version} {line}");
                assert_eq!(contact.photo, ContactPhotoState::Unavailable);
            }
        }
    }

    #[test]
    fn bare_uri_photo_is_in_the_url_lane() {
        let source =
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nPHOTO:ftp://x.test/a.png\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo_url: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(!cleared.contains("PHOTO"), "{cleared}");
        let inline_cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(inline_cleared.contains("PHOTO:ftp://x.test/a.png"));
    }

    #[test]
    fn check_patch_refuses_what_the_splice_refuses() {
        let photo = |media_type: &str| ContactPatch {
            photo: Some(Some(ContactPhoto {
                data: vec![1],
                media_type: Some(media_type.into()),
            })),
            ..ContactPatch::default()
        };
        assert!(check_patch(&photo("image/png")).is_ok());
        assert!(check_patch(&photo("application/octet-stream;a=b")).is_ok());
        assert_eq!(
            check_patch(&photo("image/png;name=\"\""))
                .unwrap_err()
                .field,
            "photo media type"
        );
        assert_eq!(
            check_patch(&ContactPatch {
                photo_url: Some(Some("data:image/png;base64,AA==".into())),
                ..ContactPatch::default()
            })
            .unwrap_err()
            .field,
            "photo url"
        );
    }

    /// A PHOTO URI is a URI value, not TEXT: commas and semicolons go on the
    /// wire bare, and a line break, which a URI cannot escape, is refused
    /// rather than starting a content line. Reverting `append_photo` to
    /// `text_value` writes `\,` and `\;` and accepts the line break.
    #[test]
    fn photo_uri_is_written_unescaped_and_refuses_line_breaks() {
        let url = "https://x.test/p;v=1,2?a=b,c";
        let mut lines = LineWriter::new(VCardVersion::V4);
        append_photo(&mut lines, Some(url)).expect("writable");
        assert_eq!(lines.out, format!("PHOTO;VALUE=URI:{url}\r\n"));

        let card = format!("BEGIN:VCARD\r\nFN:Ada\r\n{}END:VCARD\r\n", lines.out);
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &card);
        assert_eq!(contact.photo_url.as_deref(), Some(url));

        let mut lines = LineWriter::new(VCardVersion::V4);
        let error = append_photo(&mut lines, Some("https://x.test/a\r\nX-EVIL:1"))
            .expect_err("a line break in a URI is refused");
        assert_eq!(error.field, "photo url");
        assert!(lines.out.is_empty());
    }

    /// The photo_url write domain is what rereads unchanged: an empty link
    /// reads as no photo, and a backslash comes back TEXT-unescaped.
    #[test]
    fn photo_url_refuses_what_would_not_read_back() {
        for url in ["", "https://x.test/a\\nb.png", "https://x.test/a\\b"] {
            let error =
                append_photo(&mut LineWriter::new(VCardVersion::V4), Some(url)).expect_err(url);
            assert_eq!(error.field, "photo url", "{url}");
        }
    }

    /// An empty `VALUE=URI` line is in the URL lane: a URL clear or
    /// replacement removes it, and on read it neither hides an earlier URL
    /// nor marks the inline photo unavailable.
    #[test]
    fn empty_uri_photo_is_a_url_lane_line_that_reads_as_nothing() {
        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nPHOTO:https://x.test/a.png\r\nPHOTO;VALUE=URI:\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        assert_eq!(current.photo_url.as_deref(), Some("https://x.test/a.png"));
        assert_eq!(current.photo, ContactPhotoState::Absent);
        let cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo_url: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(!cleared.contains("PHOTO"), "{cleared}");
    }

    /// VALUE=URI with a binary marker contradicts itself, so the value
    /// decides: a colon cannot occur in base64. Parameter order and value
    /// position do not change the lane, and an empty conflicting payload does
    /// not replace an earlier photo.
    #[test]
    fn conflicting_photo_markers_are_settled_by_the_value() {
        let card = |photo: &str| {
            format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\n{photo}\r\nEND:VCARD\r\n")
        };
        for line in [
            "PHOTO;ENCODING=b;VALUE=URI:YWJj",
            "PHOTO;VALUE=URI,BINARY:YWJj",
            "PHOTO;VALUE=BINARY,URI:YWJj",
        ] {
            let source = card(line);
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.photo_url, None, "{line}");
            assert!(
                matches!(&contact.photo, ContactPhotoState::Present(p) if p.data == b"abc"),
                "{line}"
            );
            let cleared = vcard_from_patch(
                &contact,
                &source,
                &ContactPatch {
                    photo: Some(None),
                    ..ContactPatch::default()
                },
            );
            assert!(!cleared.contains("PHOTO"), "{line}: {cleared}");
        }
        for (line, url) in [
            ("PHOTO;ENCODING=b;VALUE=URI:x:portrait", "x:portrait"),
            (
                "PHOTO;VALUE=URI;ENCODING=b:https://x.test/a.png",
                "https://x.test/a.png",
            ),
        ] {
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &card(line));
            assert_eq!(contact.photo_url.as_deref(), Some(url), "{line}");
        }
        let line = "PHOTO;VALUE=URI;ENCODING=b:DATA:image/png;base64,AQ==";
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &card(line));
        assert_eq!(contact.photo_url, None);
        assert!(matches!(contact.photo, ContactPhotoState::Present(_)));

        let source = card("PHOTO;ENCODING=b;TYPE=PNG:AQ==\r\nPHOTO;VALUE=URI,BINARY:");
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        assert!(matches!(&contact.photo, ContactPhotoState::Present(p) if p.data == [1]));
    }

    /// A FN synthesized from the server's N is the server's data: a control
    /// character in it is dropped rather than failing the caller's edit.
    #[test]
    fn synthesized_fn_drops_controls_from_the_servers_name() {
        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nN:Smith;Ada\u{b}Marie;;;\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let written = super::vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new("hi"),
                )),
                ..ContactPatch::default()
            },
        )
        .expect("a server-sourced name does not fail the edit")
        .expect("changed");
        assert!(written.contains("FN:AdaMarie Smith"), "{written}");
        assert!(written.contains("N:Smith;Ada\u{b}Marie;;;"), "{written}");
    }

    /// A well-formed media type the writer cannot carry is a `Photo`
    /// violation; a malformed one is left to the writer's Malformed refusal.
    #[test]
    fn unrepresentable_photo_media_type_is_a_photo_violation() {
        let violations = |media_type: &str| {
            contact_field_violations(
                &[],
                &[],
                &[],
                Some(&ContactPhoto {
                    data: vec![1],
                    media_type: Some(media_type.into()),
                }),
            )
        };
        for media_type in [
            "image/png;name=\"\"",
            "image/png;name*=utf-8''a",
            "image/png;\tprofile=x",
        ] {
            assert_eq!(
                violations(media_type),
                vec![FieldViolation::field(
                    PayloadField::Photo,
                    FieldConstraint::MediaTypeUnsupported
                )],
                "{media_type}"
            );
            assert!(
                check_patch(&ContactPatch {
                    photo: Some(Some(ContactPhoto {
                        data: vec![1],
                        media_type: Some(media_type.into()),
                    })),
                    ..ContactPatch::default()
                })
                .is_err()
            );
        }
        for media_type in ["image/png", "PNG", "", "image/", "P#G", "image/png\u{0}"] {
            assert!(violations(media_type).is_empty(), "{media_type}");
        }
    }

    #[test]
    fn unescape_text_handles_adjacent_backslashes_in_a_single_pass() {
        // Raw `\\n` is an escaped backslash followed by a literal n, not a
        // newline; an ordering-dependent replace-chain corrupts it.
        assert_eq!(unescape_text("a\\\\nb"), "a\\nb");
        assert_eq!(unescape_text("line\\nbreak"), "line\nbreak");
        assert_eq!(unescape_text("semi\\;comma\\,"), "semi;comma,");
        // Unknown escapes and a trailing backslash pass through verbatim.
        assert_eq!(unescape_text("odd\\x"), "odd\\x");
        assert_eq!(unescape_text("tail\\"), "tail\\");
    }

    #[test]
    fn escape_then_unescape_round_trips_text() {
        let original = "a,b;c\\d\nnewline";
        assert_eq!(unescape_text(&escape_text(original)), original);
    }

    #[test]
    fn adr_po_box_and_extended_round_trip() {
        // A real PO-box / extended-address must not be dropped on parse; the
        // model carries them as leading street entries.
        let contact = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nFN:Ada\r\nADR;TYPE=work:PO Box 1;Suite 5;1 Main St;Town;Region;12345;US\r\nEND:VCARD\r\n",
        );
        assert_eq!(
            contact.addresses[0].street,
            vec!["PO Box 1", "Suite 5", "1 Main St"]
        );
        assert_eq!(contact.addresses[0].locality.as_deref(), Some("Town"));
        assert_eq!(contact.addresses[0].postal_code.as_deref(), Some("12345"));
        assert_eq!(contact.addresses[0].country.as_deref(), Some("US"));
    }

    #[test]
    fn vcard_from_create_v4_emits_data_uri_photo() {
        // A 4.0 card must use the data: URI inline PHOTO form, not the 3.0
        // ENCODING=b form.
        let mut lines = LineWriter::new(VCardVersion::V4);
        append_inline_photo(
            &mut lines,
            Some(&ContactPhoto {
                data: vec![1, 2, 3, 4],
                media_type: Some("PNG".to_string()),
            }),
        )
        .expect("writable");
        assert_eq!(lines.out, "PHOTO:data:image/png;base64,AQIDBA==\r\n");
    }

    fn refused_create(contact: &ContactCreate) -> VCardWriteError {
        super::vcard_from_create(contact, "id-1").expect_err("the writer must refuse this value")
    }

    /// TEXT and parameter values holding a control character other than tab,
    /// CR and LF are refused and named, on create and on patch, never
    /// stripped. CR and LF stay escaped (TEXT) or caret-encoded (parameters),
    /// and the inline PHOTO data URI, which has no escape form, refuses any
    /// control character. Reverting `text_value`, `param_value` or the data URI
    /// guard to a pass-through writes the value.
    #[test]
    fn writers_refuse_control_characters_and_still_encode_line_breaks() {
        let named = |edit: &dyn Fn(&mut ContactCreate)| {
            let mut contact = ContactCreate::default();
            edit(&mut contact);
            refused_create(&contact).field
        };
        assert_eq!(
            named(&|c| c.display_name = Some("Ada\u{0}Lovelace".to_string())),
            "display name"
        );
        assert_eq!(
            named(&|c| c.emails = vec![ContactEmail {
                id: None,
                value: "a@example.test\u{7}".to_string(),
                kind: None,
                is_primary: false,
            }]),
            "email"
        );
        assert_eq!(
            named(&|c| c.emails = vec![ContactEmail {
                id: None,
                value: "a@example.test".to_string(),
                kind: Some("ho\u{1}me".to_string()),
                is_primary: false,
            }]),
            "email type"
        );
        assert_eq!(
            named(&|c| c.phones = vec![ContactPhone {
                id: None,
                value: "+1\u{8}".to_string(),
                kind: None,
                is_primary: false,
            }]),
            "phone"
        );
        assert_eq!(
            named(&|c| c.organizations = vec![ContactOrganization {
                id: None,
                units: Vec::new(),
                company: "Ac\u{b}me".to_string(),
                title: None,
            }]),
            "organization name"
        );
        assert_eq!(
            named(&|c| c.organizations = vec![ContactOrganization {
                id: None,
                units: Vec::new(),
                company: "Acme".to_string(),
                title: Some("Boss\u{7f}".to_string()),
            }]),
            "organization title"
        );
        assert_eq!(
            named(&|c| c.addresses = vec![ContactAddress {
                id: None,
                kind: None,
                formatted: None,
                street: vec!["1 Main\u{c}St".to_string()],
                locality: None,
                region: None,
                postal_code: None,
                country: None,
                is_primary: false
            }]),
            "address street"
        );
        assert_eq!(
            named(&|c| c.addresses = vec![ContactAddress {
                id: None,
                kind: None,
                formatted: None,
                street: Vec::new(),
                locality: None,
                region: None,
                postal_code: None,
                country: Some("No\u{0}rway".to_string()),
                is_primary: false
            }]),
            "address country"
        );
        assert_eq!(
            named(&|c| c.notes = Some(bifrost_types::ContactNote::new("note\u{1b}"))),
            "notes"
        );
        assert_eq!(
            named(&|c| c.photo_url = Some("https://x.test/\u{0}".to_string())),
            "photo url"
        );
        assert_eq!(
            super::vcard_from_create(&ContactCreate::default(), "id\u{0}1")
                .expect_err("uid")
                .field,
            "uid"
        );

        // The 4.0 data URI carries the media type unescaped: even a line
        // break is refused rather than injecting a content line.
        let mut lines = LineWriter::new(VCardVersion::V4);
        let error = append_inline_photo(
            &mut lines,
            Some(&ContactPhoto {
                data: vec![1],
                media_type: Some("image/png\r\nX-EVIL:1".to_string()),
            }),
        )
        .expect_err("a line break in the media type is refused");
        assert_eq!(error.field, "photo media type");
        assert!(lines.out.is_empty());

        // Patch path: same emitters, same refusal.
        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let error = super::vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new("a\u{0}b"),
                )),
                ..ContactPatch::default()
            },
        )
        .expect_err("a control character in a patched note is refused");
        assert_eq!(error.field, "notes");

        // Line breaks and tab remain writable and stay ONE content line.
        let contact = ContactCreate {
            notes: Some(bifrost_types::ContactNote::new(
                "one\r\ntwo\tthree\rfour\nfive",
            )),
            display_name: Some("Ada".to_string()),
            emails: vec![ContactEmail {
                id: None,
                value: "a@example.test".to_string(),
                kind: Some("ho\r\nme".to_string()),
                is_primary: false,
            }],
            ..ContactCreate::default()
        };
        let data = super::vcard_from_create(&contact, "id-1").expect("line breaks are writable");
        assert!(
            data.contains("NOTE:one\\ntwo\tthree\\nfour\\nfive\r\n"),
            "{data}"
        );
        assert!(
            data.contains("EMAIL;TYPE=ho^nme:a@example.test\r\n"),
            "{data}"
        );
    }

    #[test]
    fn vcard_patch_into_v3_card_emits_v3_photo() {
        // Patching a photo into a card declared VERSION:3.0 must use the 3.0
        // ENCODING=b form, not 4.0 data:.
        let current = parse_contact(
            "/ab/1.vcf".to_string(),
            None,
            None,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n",
        );
        let updated = vcard_from_patch(
            &current,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n",
            &ContactPatch {
                photo: Some(Some(ContactPhoto {
                    data: vec![1, 2, 3, 4],
                    media_type: Some("PNG".to_string()),
                })),
                ..ContactPatch::default()
            },
        );
        assert!(updated.contains("PHOTO;ENCODING=b;TYPE=PNG:AQIDBA=="));
        assert!(!updated.contains("data:image"));
        assert!(updated.contains("VERSION:3.0"));
    }

    /// A non-image media type read from a server-served 3.0 data: URI is
    /// written back as a data: URI, not relabeled as an image TYPE hint, and
    /// reads back with the same type and the new bytes.
    #[test]
    fn v3_photo_patch_keeps_a_non_image_media_type() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO;VALUE=URI:data:application/octet-stream;base64,AQI=\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let ContactPhotoState::Present(photo) = &current.photo else {
            panic!("inline photo read: {:?}", current.photo);
        };
        assert_eq!(
            photo.media_type.as_deref(),
            Some("application/octet-stream")
        );
        let updated = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(Some(ContactPhoto {
                    data: vec![1, 2, 3, 4],
                    media_type: photo.media_type.clone(),
                })),
                ..ContactPatch::default()
            },
        );
        assert!(
            updated.contains("PHOTO;VALUE=URI:data:application/octet-stream;base64,AQIDBA=="),
            "{updated}"
        );
        assert!(!updated.contains("TYPE=OCTET-STREAM"));
        let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &updated);
        assert_eq!(reread.photo_url, None);
        let ContactPhotoState::Present(photo) = &reread.photo else {
            panic!("inline photo reread: {:?}", reread.photo);
        };
        assert_eq!(photo.data, vec![1, 2, 3, 4]);
        assert_eq!(
            photo.media_type.as_deref(),
            Some("application/octet-stream")
        );
    }

    /// Media types a data: URI or a TYPE hint cannot carry unchanged are
    /// refused before any PUT, on every version.
    #[test]
    fn unrepresentable_photo_media_types_are_refused() {
        for version in [VCardVersion::V21, VCardVersion::V3, VCardVersion::V4] {
            for media_type in [
                "PNG;profile=x",
                "image/png;profile",
                "image/png;",
                "image/png;name=\"a",
                "image/png;name=\"\"",
                "image/png;name*=utf-8''a",
                "image/png;name=\"a\tb\"",
                "image/png;name=\"caf\u{e9}\"",
                "application/x#y",
                "application/x%2Fy",
                "application/",
                "/png",
                "image/svg xml",
            ] {
                let error = append_inline_photo(
                    &mut LineWriter::new(version),
                    Some(&ContactPhoto {
                        data: vec![1],
                        media_type: Some(media_type.to_string()),
                    }),
                )
                .expect_err(media_type);
                assert_eq!(error.field, "photo media type", "{media_type}");
            }
        }
        let mut lines = LineWriter::new(VCardVersion::V3);
        append_inline_photo(
            &mut lines,
            Some(&ContactPhoto {
                data: vec![1],
                media_type: Some("image/svg+xml".to_string()),
            }),
        )
        .expect("plain image type");
        assert_eq!(lines.out, "PHOTO;ENCODING=b;TYPE=SVG+XML:AQ==\r\n");
    }

    /// An independently authored data: URI with an uppercase scheme and
    /// marker, a percent-encoded payload and a parameter value whose decoded
    /// form holds `;`, `=`, `,` and `"` reads as one parameter, survives an
    /// explicit photo re-save on both versions, and leaves the external URL
    /// PHOTO alone.
    #[test]
    fn parameterised_data_uri_photo_round_trips() {
        let url_line = "PHOTO;VALUE=URI:https://example.test/a.png\r\n";
        for (version, prefix) in [("3.0", "PHOTO;VALUE=URI:"), ("4.0", "PHOTO:")] {
            let source = format!(
                "BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{url_line}{prefix}DATA:image/png;name=a%3Bb%3Dc%2C%22;BASE64,AQ%3D%3D\r\nEND:VCARD\r\n"
            );
            let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(
                current.photo_url.as_deref(),
                Some("https://example.test/a.png")
            );
            let ContactPhotoState::Present(photo) = &current.photo else {
                panic!("inline photo read: {:?}", current.photo);
            };
            assert_eq!(photo.data, vec![1]);
            let media_type = photo.media_type.clone().expect("media type");
            assert_eq!(media_type, "image/png;name=\"a;b=c,\\\"\"");
            let parsed = MediaType::parse(&media_type).expect("valid media type");
            assert_eq!(parsed.params().count(), 1);
            assert_eq!(parsed.param("name"), Some("a;b=c,\""));

            let updated = vcard_from_patch(
                &current,
                &source,
                &ContactPatch {
                    photo: Some(Some(ContactPhoto {
                        data: vec![1, 2, 3, 4],
                        media_type: Some(media_type.clone()),
                    })),
                    ..ContactPatch::default()
                },
            );
            assert!(updated.contains(url_line), "{updated}");
            assert!(!updated.contains("DATA:"), "{updated}");
            assert!(
                updated.contains(&format!(
                    "{prefix}data:image/png;name=a%3Bb%3Dc%2C%22;base64,AQIDBA=="
                )),
                "{updated}"
            );
            let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &updated);
            let ContactPhotoState::Present(photo) = &reread.photo else {
                panic!("inline photo reread: {:?}", reread.photo);
            };
            assert_eq!(photo.data, vec![1, 2, 3, 4]);
            assert_eq!(photo.media_type.as_deref(), Some(media_type.as_str()));
        }
    }

    /// A 3.0 binary PHOTO carrying a parameterised MEDIATYPE reads it in
    /// preference to the TYPE hint, and a copy to another card writes it as a
    /// data: URI instead of refusing it.
    #[test]
    fn v3_binary_parameterised_mediatype_round_trips() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO;ENCODING=b;TYPE=PNG;MEDIATYPE=\"image/png;profile=x\":AQ==\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let photo = current.photo.photo().expect("inline photo").clone();
        assert_eq!(photo.media_type.as_deref(), Some("image/png;profile=x"));
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Bob\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/2.vcf".to_string(), None, None, source);
        let updated = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(Some(photo.clone())),
                ..ContactPatch::default()
            },
        );
        assert!(
            updated.contains("PHOTO;VALUE=URI:data:image/png;profile=x;base64,AQ=="),
            "{updated}"
        );
        let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &updated);
        assert_eq!(reread.photo.photo(), Some(&photo));
    }

    /// Unusable metadata never yields a media type an explicit re-save would
    /// refuse: a bad MEDIATYPE falls back to a usable TYPE, and malformed
    /// data: metadata keeps the bytes with no media type.
    #[test]
    fn unusable_photo_metadata_keeps_the_bytes_without_a_media_type() {
        let read = |line: &str| {
            let source = format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\n{line}\r\nEND:VCARD\r\n");
            parse_contact("/ab/1.vcf".to_string(), None, None, &source)
                .photo
                .photo()
                .cloned()
                .expect("inline photo")
        };
        let photo = read("PHOTO;ENCODING=b;MEDIATYPE=garbage;TYPE=PNG:AQ==");
        assert_eq!(photo.media_type.as_deref(), Some("PNG"));
        let photo = read("PHOTO;ENCODING=b;TYPE=\"bad hint\":AQ==");
        assert_eq!(photo.media_type, None);
        for line in [
            "PHOTO;VALUE=URI:data:image/png;name%3Dx%3Bprofile=y;base64,AQ==",
            "PHOTO;VALUE=URI:data:image/png;base64;base64,AQ==",
            "PHOTO;VALUE=URI:data:image/png;name=%FF;base64,AQ==",
            "PHOTO;VALUE=URI:data:image/x%23y;base64,AQ==",
            "PHOTO;VALUE=URI:data:;base64,AQ==",
        ] {
            let photo = read(line);
            assert_eq!(photo.data, vec![1], "{line}");
            assert_eq!(photo.media_type, None, "{line}");
        }
        // RFC 2397: parameters with no essence mean text/plain.
        let photo = read("PHOTO;VALUE=URI:data:;charset=US-ASCII;base64,QQ==");
        assert_eq!(
            photo.media_type.as_deref(),
            Some("text/plain;charset=US-ASCII")
        );
    }

    /// Without the base64 marker the payload is the percent-decoded bytes
    /// themselves, not base64 text.
    #[test]
    fn data_uri_photo_without_base64_marker_is_literal_bytes() {
        let source =
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nPHOTO:data:image/png,AAAA%01\r\nEND:VCARD\r\n";
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let photo = contact.photo.photo().expect("inline photo");
        assert_eq!(photo.data, b"AAAA\x01".to_vec());
    }

    /// Schemes are case-insensitive: an uppercase `HTTPS:` is a photo URL, a
    /// malformed uppercase `DATA:` line is in the inline lane (an inline clear
    /// removes it, a URL clear keeps it), and `photo_url` refuses a data: URI.
    #[test]
    fn photo_schemes_match_case_insensitively() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO:HTTPS://example.test/a.png\r\nPHOTO;VALUE=URI:DATA:image/png;base64,!\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        assert_eq!(
            current.photo_url.as_deref(),
            Some("HTTPS://example.test/a.png")
        );
        assert!(matches!(current.photo, ContactPhotoState::Unavailable));
        let cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(!cleared.contains("DATA:"), "{cleared}");
        assert!(cleared.contains("HTTPS://example.test/a.png"), "{cleared}");
        let url_cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo_url: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(url_cleared.contains("DATA:"), "{url_cleared}");
        assert!(!url_cleared.contains("HTTPS:"), "{url_cleared}");

        for url in ["DATA:image/png;base64,AQ==", "data:image/png;base64,AQ=="] {
            let error =
                append_photo(&mut LineWriter::new(VCardVersion::V4), Some(url)).expect_err(url);
            assert_eq!(error.field, "photo url");
        }
    }

    #[test]
    fn vcard_from_patch_preserves_unmodeled_properties() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:legacy-contact.vcf\r\nFN:Ada\r\nN:Lovelace;Ada;;;\r\nBDAY:18151210\r\nX-CUSTOM:value\r\nEMAIL;TYPE=work:old@example.test\r\nEND:VCARD\r\n";
        let current = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            Some("etag".to_string()),
            source,
        );
        let patch = ContactPatch {
            emails: Some(vec![ContactEmail {
                id: None,
                value: "new@example.test".to_string(),
                kind: Some("home".to_string()),
                is_primary: true,
            }]),
            ..ContactPatch::default()
        };

        let data = vcard_from_patch(&current, source, &patch);

        assert!(data.contains("\r\nUID:legacy-contact.vcf\r\n"));
        assert!(data.contains("N:Lovelace;Ada;;;"));
        assert!(data.contains("BDAY:18151210"));
        assert!(data.contains("X-CUSTOM:value"));
        assert!(!data.contains("old@example.test"));
        // The card is 3.0, so the preference marker is the 3.0 TYPE=PREF form.
        assert!(data.contains("EMAIL;TYPE=home;TYPE=PREF:new@example.test"));
    }

    #[test]
    fn vcard_from_patch_keeps_apple_group_prefix() {
        // The Apple Contacts shape: a grouped EMAIL paired with an X-ABLabel.
        // Patching the emails must keep the group on the rewritten EMAIL so the
        // X-ABLabel (preserved verbatim) stays bound to it.
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nitem1.EMAIL;TYPE=INTERNET:old@example.test\r\nitem1.X-ABLabel:Work\r\nEND:VCARD\r\n";
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        let updated = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                emails: Some(vec![ContactEmail {
                    id: current.emails[0].id.clone(),
                    value: "new@example.test".to_string(),
                    kind: Some("internet".to_string()),
                    is_primary: false,
                }]),
                ..ContactPatch::default()
            },
        );

        assert!(updated.contains("item1.EMAIL;TYPE=INTERNET:new@example.test"));
        assert!(updated.contains("item1.X-ABLabel:Work"));
        assert!(!updated.contains("old@example.test"));
    }

    #[test]
    fn long_preserved_line_round_trips_losslessly_through_patch() {
        // A long folded preserved value must come back byte-identical after a
        // patch that does not touch it: no unfold/refold of unmodeled lines.
        let long_value = "x:    y ".repeat(40);
        let escaped = long_value.replace(',', "\\,");
        let mut source = String::from(
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nEMAIL;TYPE=work:old@example.test\r\nNOTE:",
        );
        for (index, chunk) in escaped.as_bytes().chunks(40).enumerate() {
            if index > 0 {
                source.push_str("\r\n ");
            }
            source.push_str(std::str::from_utf8(chunk).unwrap());
        }
        source.push_str("\r\nEND:VCARD\r\n");

        let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        assert_eq!(
            current.notes.as_ref().map(|note| note.text.as_str()),
            Some(long_value.as_str())
        );

        let patched = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                emails: Some(vec![ContactEmail {
                    id: None,
                    value: "new@example.test".to_string(),
                    kind: None,
                    is_primary: false,
                }]),
                ..ContactPatch::default()
            },
        );

        let reparsed = parse_contact("/ab/1.vcf".to_string(), None, None, &patched);
        assert!(patched.contains("new@example.test"));
        assert_eq!(
            reparsed.notes.as_ref().map(|note| note.text.as_str()),
            Some(long_value.as_str())
        );
    }

    #[test]
    fn malformed_resource_is_a_per_resource_projection_failure() {
        // An unterminated quoted parameter is a tokenizer error; the projector
        // returns Err so the caller can route the resource to failed_ids
        // instead of failing the whole sync.
        let data =
            "BEGIN:VCARD\r\nFN:Ada\r\nEMAIL;TYPE=\"unterminated:ada@example.test\r\nEND:VCARD\r\n";
        assert!(contact_from_vcard("/ab/1.vcf".to_string(), None, None, data).is_err());
    }

    #[test]
    fn vcard_from_patch_clears_photo_only_when_requested() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO;ENCODING=b;TYPE=JPEG:abcd\r\nEND:VCARD\r\n";
        let current = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            None,
            source,
        );

        let unchanged = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new("note"),
                )),
                ..ContactPatch::default()
            },
        );
        assert!(unchanged.contains("PHOTO;ENCODING=b;TYPE=JPEG:abcd"));

        let cleared = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(None),
                ..ContactPatch::default()
            },
        );
        assert!(!cleared.contains("PHOTO;ENCODING=b;TYPE=JPEG"));
    }

    #[test]
    fn opaque_photo_can_be_cleared_or_replaced_by_inline_patch() {
        let opaque = "item1.PHOTO;TYPE=PNG:AQID\r\n BA==\r\n";
        let url = "PHOTO:https://example.test/old.png\r\n";
        for version in ["3.0", "4.0"] {
            let source =
                format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{opaque}{url}END:VCARD\r\n");
            let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(current.photo, ContactPhotoState::Unavailable);

            for patch in [
                ContactPatch {
                    notes: Some(bifrost_types::ContactNoteEdit::Set(
                        bifrost_types::ContactNote::new("Updated note"),
                    )),
                    ..ContactPatch::default()
                },
                ContactPatch {
                    photo_url: Some(None),
                    ..ContactPatch::default()
                },
            ] {
                let written = vcard_from_patch(&current, &source, &patch);
                assert!(written.contains(opaque), "{written}");
            }

            let replacement = ContactPhoto {
                data: vec![5, 6, 7],
                media_type: Some("application/octet-stream".into()),
            };
            for photo in [None, Some(replacement)] {
                let patch = ContactPatch {
                    photo: Some(photo.clone()),
                    ..ContactPatch::default()
                };
                let written = vcard_from_patch(&current, &source, &patch);
                assert!(!written.contains(opaque), "{written}");
                assert!(written.contains(url), "{written}");
                let reparsed = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
                assert_eq!(
                    reparsed.photo,
                    photo.map_or(ContactPhotoState::Absent, ContactPhotoState::Present)
                );
            }
        }
    }

    #[test]
    fn photo_patches_preserve_the_other_representation() {
        let url_line = "item1.PHOTO;VALUE=\"URI\";X-META=\"a:b\":content://photos/\r\n 1\r\n";
        for (version, inline_line) in [
            ("3.0", "item2.PHOTO;ENCODING=b;TYPE=PNG:AQID\r\n\tBA==\r\n"),
            (
                "4.0",
                "item2.PHO\r\n TO;VALUE=URI:da\r\n ta:image/png;base64,AQIDBA==\r\n",
            ),
        ] {
            let source = format!(
                "BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{url_line}{inline_line}END:VCARD\r\n"
            );
            let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(current.photo_url.as_deref(), Some("content://photos/1"));
            assert_eq!(
                current.photo.photo().map(|photo| photo.data.as_slice()),
                Some(&[1, 2, 3, 4][..])
            );

            let new_photo = ContactPhoto {
                data: vec![5, 6, 7],
                media_type: None,
            };
            let new_url = "https://example.test/new.png".to_string();
            let inline_patches = [None, Some(new_photo)].map(|photo| {
                (
                    ContactPatch {
                        photo: Some(photo),
                        ..ContactPatch::default()
                    },
                    inline_line,
                    url_line,
                )
            });
            let url_patches = [None, Some(new_url)].map(|photo_url| {
                (
                    ContactPatch {
                        photo_url: Some(photo_url),
                        ..ContactPatch::default()
                    },
                    url_line,
                    inline_line,
                )
            });
            for (patch, removed, kept) in inline_patches.into_iter().chain(url_patches) {
                let written = vcard_from_patch(&current, &source, &patch);
                assert!(written.contains(kept), "{written}");
                assert!(!written.contains(removed), "{written}");
                let reparsed = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
                assert_eq!(
                    &reparsed.photo_url,
                    patch.photo_url.as_ref().unwrap_or(&current.photo_url)
                );
                let expected_photo = match &patch.photo {
                    Some(photo) => photo.as_ref(),
                    None => current.photo.photo(),
                };
                assert_eq!(
                    reparsed.photo.photo().map(|photo| photo.data.as_slice()),
                    expected_photo.map(|photo| photo.data.as_slice())
                );
            }
        }
    }

    #[test]
    fn vcard_from_patch_writes_inline_photo() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nPHOTO;ENCODING=b;TYPE=JPEG:abcd\r\nEND:VCARD\r\n";
        let current = parse_contact(
            "/ab/1.vcf".to_string(),
            Some(AddressBookId("/ab/".to_string())),
            None,
            source,
        );

        let updated = vcard_from_patch(
            &current,
            source,
            &ContactPatch {
                photo: Some(Some(ContactPhoto {
                    data: vec![1, 2, 3, 4],
                    media_type: Some("PNG".to_string()),
                })),
                ..ContactPatch::default()
            },
        );

        assert!(updated.contains("PHOTO;ENCODING=b;TYPE=PNG:AQIDBA=="));
        assert!(!updated.contains("PHOTO;ENCODING=b;TYPE=JPEG:abcd"));
    }

    const V21_HEAD: &str = "BEGIN:VCARD\r\nVERSION:2.1\r\nN:Doe;Jane\r\n";

    /// Patch a 2.1 card and return the new lines alone. Everything the patch
    /// does not name, the missing FN included, must be left as it was.
    fn v21_patch(patch: &ContactPatch) -> (String, ContactCard) {
        let tail = "X-KEEP:a\\nb\r\nEND:VCARD\r\n";
        let source = format!("{V21_HEAD}{tail}");
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        check_patch(patch).expect("writable before the card is known");
        let written = vcard_from_patch(&current, &source, patch);
        let new = written
            .strip_prefix(V21_HEAD)
            .and_then(|rest| rest.strip_prefix("X-KEEP:a\\nb\r\n"))
            .and_then(|rest| rest.strip_suffix("END:VCARD\r\n"))
            .expect("untouched lines are kept")
            .to_string();
        let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
        assert_eq!(reread.display_name.as_deref(), Some("Jane Doe"));
        (new, reread)
    }

    #[test]
    fn v21_patch_writes_v21_preference_labels_and_link() {
        let email = |value: &str, kind: &str, is_primary| ContactEmail {
            id: None,
            value: value.to_string(),
            kind: Some(kind.to_string()),
            is_primary,
        };
        let patch = ContactPatch {
            emails: Some(vec![
                email("a@x.test", "work,mobile", true),
                email("b@x.test", "desk:w.;\"^", false),
                email("c@x.test", "b\u{fc}ro 1", false),
                email("d@x.test", " pref", false),
            ]),
            photo_url: Some(Some(format!("https://x.test/{}", "a,b;".repeat(30)))),
            ..ContactPatch::default()
        };
        let (new, reread) = v21_patch(&patch);
        assert_eq!(
            new,
            format!(
                concat!(
                    "EMAIL;TYPE=work;TYPE=mobile;TYPE=PREF:a@x.test\r\n",
                    "EMAIL;X-BIFROST-TYPE=desk%3Aw%2E%3B%22%5E:b@x.test\r\n",
                    "EMAIL;X-BIFROST-TYPE=b%C3%BCro%201:c@x.test\r\n",
                    "EMAIL;X-BIFROST-TYPE=%20pref:d@x.test\r\n",
                    "PHOTO;VALUE=URL:https://x.test/{}\r\n",
                ),
                "a,b;".repeat(30)
            )
        );
        assert_eq!(Some(bare_emails(&reread)), patch.emails);
        assert_eq!(Some(reread.photo_url), patch.photo_url);
    }

    /// The extension reads as a label on any version; a malformed value is an
    /// unknown parameter.
    #[test]
    fn extended_type_reads_as_a_label_unless_malformed() {
        for (value, kind) in [
            ("desk%3Awest", "desk:west,home"),
            ("home%+Aoffice", "home"),
            ("home%2", "home"),
            ("%FF", "home"),
        ] {
            let source = format!("{V21_HEAD}TEL;X-BIFROST-TYPE={value};HOME:1\r\nEND:VCARD\r\n");
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.phones[0].kind.as_deref(), Some(kind), "{value}");
        }
    }

    #[test]
    fn v21_patch_writes_plain_or_quoted_printable_text() {
        for (note, line) in [
            ("a, b; c=d", "NOTE:a, b; c=d\r\n"),
            (
                "C:\\new\nx",
                "NOTE;ENCODING=QUOTED-PRINTABLE:C=3A=5Cnew=0D=0Ax\r\n",
            ),
            (" x ", "NOTE;ENCODING=QUOTED-PRINTABLE:=20x=20\r\n"),
            (
                "J\u{f6}rg D",
                "NOTE;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:J=C3=B6rg D\r\n",
            ),
        ] {
            let (new, reread) = v21_patch(&ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new(note),
                )),
                ..ContactPatch::default()
            });
            assert_eq!(new, line);
            assert_eq!(
                reread.notes.as_ref().map(|note| note.text.as_str()),
                Some(note)
            );
        }

        let address = ContactAddress {
            id: None,
            kind: Some("home".to_string()),
            formatted: None,
            street: vec!["1 Main; St".to_string(), "Unit 2".to_string()],
            locality: Some("Troms\u{f8}".to_string()),
            region: None,
            postal_code: Some("9000".to_string()),
            country: None,
            is_primary: false,
        };
        let organizations = vec![ContactOrganization {
            id: None,
            units: vec!["Lab".into()],
            company: "R\u{e9}union".to_string(),
            title: Some("Chef\\n".to_string()),
        }];
        let (new, reread) = v21_patch(&ContactPatch {
            addresses: Some(vec![address.clone()]),
            organizations: Some(organizations.clone()),
            ..ContactPatch::default()
        });
        assert_eq!(
            new.replace("=\r\n", ""),
            concat!(
                "ORG;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:R=C3=A9union;Lab\r\n",
                "TITLE;ENCODING=QUOTED-PRINTABLE:Chef=5Cn\r\n",
                "ADR;TYPE=home;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:",
                ";;1 Main=3B St=0D=0AUnit 2;Troms=C3=B8;;9000;\r\n",
            )
        );
        let mut addresses = reread.addresses;
        assert!(addresses[0].id.take().is_some());
        assert_eq!(addresses, [address]);
        let mut reread = reread.organizations;
        assert!(reread[0].id.take().is_some());
        assert_eq!(reread, organizations);
    }

    /// Every wrap position reads back whole, no line exceeds the budget, and
    /// no continuation looks like a fold or a property.
    #[test]
    fn v21_quoted_printable_wraps_without_changing_the_value() {
        for pad in 0..80 {
            let note = format!(
                "{} END:VCARD  tail=\u{e9}\u{1f600} {}",
                "x".repeat(pad),
                "TEL:1 = ".repeat(20)
            );
            let (new, reread) = v21_patch(&ContactPatch {
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new(note.as_str()),
                )),
                ..ContactPatch::default()
            });
            assert_eq!(
                reread.notes.as_ref().map(|note| note.text.as_str()),
                Some(note.as_str())
            );
            assert!(reread.phones.is_empty());
            for (index, line) in new.lines().enumerate() {
                assert!(line.len() <= LINE_OCTETS, "{line}");
                assert!(index == 0 || !line.starts_with(' ') && !line.contains(':'));
            }
        }
    }

    /// A head longer than the line budget comes from the card's own group. It
    /// is written whole and the value wraps after it.
    #[test]
    fn v21_long_head_is_not_broken() {
        let group = "g".repeat(90);
        let source = format!("{V21_HEAD}{group}.EMAIL:old@x.test\r\nEND:VCARD\r\n");
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        let written = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                emails: Some(vec![ContactEmail {
                    id: current.emails[0].id.clone(),
                    value: "new@x.test".to_string(),
                    kind: None,
                    is_primary: false,
                }]),
                ..ContactPatch::default()
            },
        );
        assert!(
            written.contains(&format!(
                "{group}.EMAIL;ENCODING=QUOTED-PRINTABLE:=\r\nnew@x.test\r\n"
            )),
            "{written}"
        );
        let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
        assert_eq!(reread.emails[0].value, "new@x.test");
    }

    #[test]
    fn v21_patch_writes_every_inline_photo_as_base64() {
        for (media_type, param, read_back) in [
            (None, "", None),
            (Some("png"), ";TYPE=PNG", Some("PNG")),
            (Some("image/jpeg"), ";TYPE=JPEG", Some("JPEG")),
            (
                Some("application/octet-stream"),
                ";X-BIFROST-TYPE=application%2Foctet-stream",
                Some("application/octet-stream"),
            ),
            (
                Some("image/vnd.x"),
                ";X-BIFROST-TYPE=image%2Fvnd%2Ex",
                Some("image/vnd.x"),
            ),
            (
                Some("image/png;name=\"a: long; name that is well past the line budget.png\""),
                ";X-BIFROST-TYPE=image%2Fpng%3Bname%3D%22a%3A%20long%3B%20name%20that%20is%20well%20past%20the%20line%20budget%2Epng%22",
                Some("image/png;name=\"a: long; name that is well past the line budget.png\""),
            ),
        ] {
            let (new, reread) = v21_patch(&ContactPatch {
                photo: Some(Some(ContactPhoto {
                    data: vec![0; 58],
                    media_type: media_type.map(str::to_string),
                })),
                notes: Some(bifrost_types::ContactNoteEdit::Set(
                    bifrost_types::ContactNote::new("after"),
                )),
                ..ContactPatch::default()
            });
            assert_eq!(
                new,
                format!(
                    "NOTE:after\r\nPHOTO;ENCODING=BASE64{param}:\r\n {}\r\n {}==\r\n\r\n",
                    "A".repeat(74),
                    "A".repeat(4)
                )
            );
            let photo = reread.photo.photo().expect("inline photo");
            assert_eq!(photo.data, vec![0; 58]);
            assert_eq!(photo.media_type.as_deref(), read_back);
        }
    }

    /// An empty picture would be stored and then read as unreadable.
    #[test]
    fn empty_inline_photo_is_refused() {
        let error = check_patch(&ContactPatch {
            photo: Some(Some(ContactPhoto {
                data: Vec::new(),
                media_type: Some("image/png".to_string()),
            })),
            ..ContactPatch::default()
        })
        .expect_err("no bytes");
        assert_eq!(error.field, "photo");
    }

    /// Editing one property never changes how an untouched one reads: the
    /// decoding order follows the card's version, not what the card contains.
    #[test]
    fn v21_edit_does_not_change_how_another_property_reads() {
        let source = format!("{V21_HEAD}NOTE;QUOTED-PRINTABLE:a\\=6Eb\r\nEND:VCARD\r\n");
        let current = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
        let written = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                organizations: Some(vec![ContactOrganization {
                    id: None,
                    units: Vec::new(),
                    company: String::new(),
                    title: Some("C:\\new".to_string()),
                }]),
                ..ContactPatch::default()
            },
        );
        assert!(written.contains("=5C"), "{written}");
        let reread = parse_contact("/ab/1.vcf".to_string(), None, None, &written);
        assert_eq!(reread.notes, current.notes);
    }

    /// `=5C` is a typed backslash on 2.1 and may be an escape on later
    /// versions. Encoded line breaks read as LF, inside a street too.
    #[test]
    fn quoted_printable_backslashes_follow_the_card_version() {
        for (version, title) in [("2.1", "a\\nb"), ("3.0", "a\nb"), ("4.0", "a\nb")] {
            let source = format!(
                concat!(
                    "BEGIN:VCARD\r\nVERSION:{}\r\nFN:Ada\r\n",
                    "TITLE;QUOTED-PRINTABLE:a=5Cnb\r\n",
                    "NOTE;QUOTED-PRINTABLE:a\\nb\r\n",
                    "ADR;QUOTED-PRINTABLE:;;1 Main=0D=0AUnit 2;;;;\r\nEND:VCARD\r\n",
                ),
                version
            );
            let contact = parse_contact("/ab/1.vcf".to_string(), None, None, &source);
            assert_eq!(contact.organizations[0].title.as_deref(), Some(title));
            assert_eq!(
                contact.notes.as_ref().map(|note| note.text.as_str()),
                Some("a\nb")
            );
            assert_eq!(contact.addresses[0].street, ["1 Main", "Unit 2"]);
        }
    }

    /// The contact's own fields, and nothing of the assistant's.
    fn assert_owner_only(source: &str) -> ContactCard {
        let contact = parse_contact("/ab/1.vcf".to_string(), None, None, source);
        assert_eq!(contact.display_name.as_deref(), Some("Alice Owner"));
        assert!(
            contact.emails.iter().all(|e| !e.value.contains("bob"))
                && contact.phones.iter().all(|p| p.value != "999"),
            "{source}"
        );
        contact
    }

    const ASSISTANT: &str = concat!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Assistant;Bob\r\nFN:Bob Assistant\r\n",
        "item1.EMAIL;PREF:bob@x.test\r\nitem1.X-ABLabel:Desk\r\nTEL:999\r\n",
        "ORG:Bob Ltd\r\nTITLE:Aide\r\nADR:;;Bob St;;;;\r\nNOTE:bob\r\n",
        "PHOTO;VALUE=URL:https://x.test/bob.png\r\nSORT-STRING:Bob\r\nBROKEN\r\n",
        "AGENT:\r\nBEGIN:VCARD\r\nTEL:999\r\nEND:VCARD\r\nTEL:999\r\nEND:VCARD\r\n",
    );

    fn alice(value: &str) -> ContactEmail {
        ContactEmail {
            id: None,
            value: value.to_string(),
            kind: None,
            is_primary: false,
        }
    }

    /// The assistant's card is neither read as the contact nor touched by a
    /// patch of every field, in both 2.1 spellings.
    #[test]
    fn agent_card_is_not_the_contacts() {
        for opener in [
            "AGENT:\r\n",
            "agent: \r\n\r\n",
            "a.AGENT;X=\":\":",
            "AGENT:",
        ] {
            let agent = format!("{opener}{ASSISTANT}");
            let source = format!(
                "BEGIN:VCARD\r\n{agent}VERSION:2.1\r\nN:Owner;Alice\r\nEMAIL:alice@x.test\r\nEND:VCARD\r\n"
            );
            let current = assert_owner_only(&source);
            assert_eq!(bare_emails(&current), [alice("alice@x.test")]);
            assert!(current.organizations.is_empty() && current.addresses.is_empty());
            assert_eq!((&current.notes, &current.photo_url), (&None, &None));
            let directory = directory_from_vcard(&source).unwrap().unwrap();
            assert_eq!(directory.email, "alice@x.test");

            let written = vcard_from_patch(
                &current,
                &source,
                &ContactPatch {
                    display_name: Some(Some("Alicia Owner".to_string())),
                    emails: Some(vec![alice("new@x.test")]),
                    phones: Some(Vec::new()),
                    organizations: Some(Vec::new()),
                    addresses: Some(Vec::new()),
                    notes: Some(bifrost_types::ContactNoteEdit::Clear(
                        bifrost_types::ContactEntryId::new(&["missing"]),
                    )),
                    photo_url: Some(None),
                    photo: Some(None),
                    ..ContactPatch::default()
                },
            );
            assert_eq!(
                written,
                format!(
                    "BEGIN:VCARD\r\n{agent}VERSION:2.1\r\nFN:Alicia Owner\r\nN:Owner;Alicia;;;\r\nEMAIL:new@x.test\r\nEND:VCARD\r\n"
                )
            );
        }
        let only = format!("BEGIN:VCARD\r\nFN:Alice Owner\r\nAGENT:\r\n{ASSISTANT}END:VCARD\r\n");
        assert_eq!(directory_from_vcard(&only).unwrap(), None);
    }

    /// Only an AGENT opens a card: a repeated BEGIN hides nothing, and a 3.0
    /// agent is one line.
    #[test]
    fn begin_without_an_agent_opens_nothing() {
        for extra in [
            "BEGIN:VCARD\r\n",
            "AGENT:BEGIN:VCARD\\nFN:Bob\\nEND:VCARD\\n\r\n",
            "AGENT:BEGIN:VCARD\r\n \\nFN:Bob\\nEND:VCARD\\n\r\n",
            "AGENT:BEGIN:VCARD\r\n\r\n\t\\nFN:Bob\\nEND:VCARD\\n\r\n",
            "AGENT;VALUE=uri:CID:bob@x.test\r\nBEGIN:VCARD\r\n",
            "AGENT:\r\n https://x.test/bob\r\nBEGIN:VCARD\r\n",
        ] {
            let source = format!(
                "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Alice Owner\r\n{extra}EMAIL:alice@x.test\r\nEND:VCARD\r\n"
            );
            assert_eq!(assert_owner_only(&source).emails.len(), 1, "{extra}");
        }
    }

    /// Soft breaks next to the bounds of an assistant's card: wrapped text
    /// that looks like a bound stays text, and a cut-off value takes no bound.
    #[test]
    fn soft_breaks_keep_the_bounds_of_an_agent_card() {
        let own = "BEGIN:VCARD\r\nVERSION:2.1\r\nN:Owner;Alice\r\n";
        let bob = "BEGIN:VCARD\r\nN:Assistant;Bob\r\n";
        let literal = "NOTE;QUOTED-PRINTABLE:literal =\r\n";
        let cut = "NOTE;QUOTED-PRINTABLE:cut=\r\n";
        for (body, emails, note) in [
            // Wrapped text in the assistant's note and in the contact's.
            (
                format!(
                    "AGENT:\r\n{bob}{literal}END:VCARD\r\nEMAIL:bob@x.test\r\nEND:VCARD\r\n{literal}BEGIN:VCARD\r\n"
                ),
                0,
                Some("literal BEGIN:VCARD"),
            ),
            (
                format!("AGENT:\r\n{bob}{cut}END:VCARD\r\nEMAIL:alice@x.test\r\n"),
                1,
                None,
            ),
            (
                format!("{cut}AGENT:\r\n{bob}EMAIL:bob@x.test\r\nEND:VCARD\r\n"),
                0,
                Some("cut="),
            ),
            (
                format!("{cut}AGENT:{bob}EMAIL:bob@x.test\r\nEND:VCARD\r\n"),
                0,
                Some("cut="),
            ),
            (
                format!("AGENT:\r\n{cut}{bob}EMAIL:bob@x.test\r\nEND:VCARD\r\n"),
                0,
                Some("cut="),
            ),
            // The property between the two lines goes, and nothing changes
            // hands.
            (
                format!("AGENT:\r\n{literal}END:VCARD\r\n{bob}EMAIL:bob@x.test\r\nEND:VCARD\r\n"),
                0,
                Some("literal END:VCARD"),
            ),
            (
                format!("AGENT:\r\nNOTE:x\r\n{bob}EMAIL:bob@x.test\r\nEND:VCARD\r\n"),
                0,
                Some("x"),
            ),
        ] {
            let source = format!("{own}{body}END:VCARD\r\n");
            let contact = assert_owner_only(&source);
            assert_eq!(contact.emails.len(), emails, "{source}");
            assert_eq!(
                contact.notes.as_ref().map(|note| note.text.as_str()),
                note,
                "{source}"
            );
            let cleared = vcard_from_patch(
                &contact,
                &source,
                &ContactPatch {
                    notes: contact
                        .notes
                        .as_ref()
                        .and_then(|note| note.id.clone())
                        .map(bifrost_types::ContactNoteEdit::Clear),
                    ..ContactPatch::default()
                },
            );
            let reread = assert_owner_only(&cleared);
            assert_eq!(reread.emails, contact.emails, "{cleared}");
            assert_eq!(reread.notes, None, "{cleared}");
        }
    }

    /// With no END left for the contact, new lines go ahead of the assistant
    /// that is still open, not of an earlier one, and ahead of a cut-off note.
    #[test]
    fn edit_goes_ahead_of_an_agent_card_that_never_ends() {
        let head = "BEGIN:VCARD\r\nVERSION:2.1\r\nN:Owner;Alice\r\n";
        let closed = "AGENT:\r\nBEGIN:VCARD\r\nTEL:999\r\nEND:VCARD\r\n";
        let cut = "NOTE;QUOTED-PRINTABLE:cut=\r\n";
        let open = "AGENT:\r\nBEGIN:VCARD\r\nTEL:999\r\nAGENT:BEGIN:VCARD\r\nEND:VCARD\r\n";
        let source = format!("{head}EMAIL:old@x.test\r\n{closed}{cut}{open}");
        let current = assert_owner_only(&source);
        let written = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                emails: Some(vec![alice("new@x.test")]),
                ..ContactPatch::default()
            },
        );
        assert_eq!(
            written,
            format!("{head}{closed}EMAIL:new@x.test\r\n{cut}{open}")
        );
        assert_eq!(
            bare_emails(&assert_owner_only(&written)),
            [alice("new@x.test")]
        );
    }
}
