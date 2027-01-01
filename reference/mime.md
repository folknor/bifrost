# bifrost-mime reference

`bifrost-mime` is the workspace's RFC 5322 / MIME crate: the tolerant inbound
parser, header and transfer decoding, body selection, address-list parsing,
the submission-envelope resolver, and the outbound renderer the account
crates compose through.

## Placement and dependency direction

The crate depends on `bifrost-types`; nothing in `bifrost-types` depends on
it. The renderer turns a `compose::SendRequest` into wire bytes and reports
`AccountError`, and its address vocabulary is the contract's
`compose::Address`, so the contract types stay in the contract crate and
MIME sits above them, and a crate that needs only the account contract
depends on `bifrost-types` alone. Consumers include `bifrost-imap`
(hydration, BODYSTRUCTURE decoding, composition, raw and draft submission),
`bifrost-google` (hydration of the Gmail MIME tree, composition),
`bifrost-smtp` (header-derived `Envelope::try_from` and the account-side
`Submission` facade), `bifrost-caldav` (address grammar), `bifrost-carddav`
(the strict media type parser behind photo media types) and `bifrost-jmap`
under its `sync` feature. The dependency graph is acyclic:
imap -> smtp -> mime -> types.

Inbound parsing is deliberately tolerant (`parse_content_type` substitutes
text/plain on malformed input). It is never an outbound validator; outbound
declarations are not checked through it. (The wire scan reads serialized
bytes through it as one reading among several, below.) The address grammar is the one
exception: its strict entry point is how bifrost-smtp constructs mailboxes.

## Reading individual parts

`parse_message_with_limits` reports the defects of each entity on
`MimePart::defects`. Each `ParsedMessage::defects` includes the root and
all its descendants. A user who receives a damaged attachment expects to
keep the other files. Check the part and its enclosing containers before
saving a file.

`MimePart::transfer_outcome()` describes transfer decoding. `Whole`
includes a valid empty body and base64 with correct or omitted padding.
`Recovered` means the parser kept bytes despite a malformed escape,
damaged base64 or ambiguous encoding. `Lost` means recovery produced
no bytes. For an unknown encoding, `Unsupported` leaves the bytes raw
and the effective type is `application/octet-stream`.
`declared_content_type()` preserves the type before that substitution,
including the `message/rfc822` default in a multipart digest.

Quoted-printable decoding goes line by line. Only LF and CRLF end a line, and
the end of the body ends the last one.

1. Literal spaces and tabs at the end of the line go, as padding that a relay
   added (RFC 2045 section 6.7, rule 3).
2. If the line now ends with `=`, that is a soft break: the next line continues
   this one. Spaces and tabs before the `=` stay, so words stay separate. A user
   who is sent `USD 1,200.50` reads one amount, also if a relay padded the wrapped
   line.
3. At the end of the body, step 2 takes a line break after the `=`. The one that
   belongs to the next delimiter counts. Without any, the body was cut or never
   encoded, and the `=` stays as a malformed escape.

The parser decodes with the first transfer field. Labels that decode the
body differently yield `ConflictingTransferEncoding`, so `7bit` beside `8bit`
does not. A continuation line resembling a transfer field yields
`FoldedTransferEncoding`, except in the `h=` list of a DKIM signature, where
healthy mail names that field. The parser still unfolds the line into the
previous field. `has_header_separator()` distinguishes an empty part
from a block of headers without a separating blank line.

`multipart_closed()` reports whether an expanded multipart has a closing
delimiter. `UnclosedMultipart` marks its absence. A multipart with content and
no delimiter line at all has that defect too, and stays a leaf. The last child may be
incomplete unless `PartCountExceeded` on that multipart means the parser
omitted later siblings. `Truncated` marks the input byte limit on the root.
Check `HeaderBlockTooLarge` before relying on a part's headers.

Set `MimeLimits::opaque_rfc822` to keep a forwarded message as a
transfer-decoded leaf. By default the parser expands it and shares the
enclosing depth and part limits. Identity decodings and multipart segments
borrow the input during parsing. The parser keeps at most one segment
beyond the remaining part count to detect overflow. Nested forwards share
their raw bytes where the encoding allows.

## Body selection

The selector in `select.rs` reads a MIME tree as a list of sections that follow
each other. Each section has a plain version, an HTML version or both:

- **`multipart/mixed`**: the sections of its children, in order. Unknown
  multipart types count as mixed.
- **`multipart/alternative`**: one section, with the last child that is complete
  as plain text and the last child that has HTML (RFC 2046 section 5.1.4). An
  older child can stand in for a [lost one](#lost-versions).
- **`multipart/related`**: the sections of its root.
- **`multipart/signed`**: the sections of its first child.
- **`multipart/encrypted`**: none.

A mail gateway that puts its notice before the original message builds a mixed
of a plain part and an alternative. An Outlook user behind such a gateway
expects to read the notice and the message below it. Showing the message alone
would hide the warning. Showing the notice alone would turn every external mail
into a banner with an attachment. A mailing list footer follows the same rule.

### Lost versions

A text part is lost if it is [damaged](#damaged-files) and its bytes hold nothing
but ASCII white space and NUL, or if it is `PartBody::Unavailable`. The versions of an
alternative say the same, so an Outlook user expects to read an older one with a
warning, and not a blank page.

- A version with a lost part gives way to the last older version of its form that
  has text and no lost part. If there is none, its form is absent, and an HTML
  reader gets the plain text. This goes for the version as a whole: what is left
  of it can be a mere footer, and it would hide the message.
- If that leaves neither form with text, the newest versions stay, with what is
  left of them.
- Damaged text that is not blank stays. One stray character in the base64 of a
  long HTML mail is no reason to show the plain text instead.
- Blank text that is not damaged stays too. The sender wrote it.

The lost version still counts until a later version of its form replaces it. It
makes the body incomplete, its defects reach an editor, and its images are listed
beside those of the version that stands in.

### What a reader gets

`select_body` and `select_body_with` return two forms of the whole message:

- **`DecodedBody::text`**: the plain versions, joined with a line break. It is
  `None` when a section has no plain version. A partial text would pass for the
  whole message, and the reader could not tell that something is missing.
- **`DecodedBody::html`**: a list of `BodyPart`, present when a section has
  HTML. A section without HTML contributes its plain text.

The HTML parts stay separate documents because they can have different authors.
In one joined document, a style rule of the sender could hide the gateway's
notice, and an unclosed element would swallow the rest. Render each part on its
own. `BodyPart::to_html` turns a single part into HTML.

`max_body_bytes` and `max_text_bytes` bound each form as a whole. A cut reports
`TextTruncated` and can leave an HTML list that ends before its first HTML part.

`DecodedBody::incomplete` tells the user that some of the message may be missing
or wrong. It is set in these cases:

- The text is cut, is not loaded, has bytes that are invalid in its charset, or
  has an unknown charset. A JMAP server reports the last one as an encoding
  problem (RFC 8621 section 4.1.4), and a user expects the same mail to have the
  same warning in every account.
- A text part that is shown, or a listed file, is
  [damaged](#damaged-files).
- A version is [lost](#lost-versions) and another one stands in for it, or a part
  is `PartBody::Unavailable`.
- The parser can have missed a part: a multipart is not closed, was not taken
  apart or is in doubt itself, or a limit was reached. This counts in a version
  that is not shown too, since a file could have been there.

Damage to the text of a version that is not shown does not count, and neither
does damage inside a forwarded message. The forward is a file, and it reports its
own damage when the user opens it.

### Excerpts

`select_excerpt` returns the start of the message as text, for a list of
messages. It takes the sections in order, each as its plain version. If that is
missing or blank, as in much advertising, it takes the text of the HTML. A part
of the message is fine here, because nobody takes an excerpt for all of it. It is
`None` only if the message has no section, as with `multipart/encrypted`.

`excerpt` does the same for `BodyPart` values that a provider has selected itself,
as JMAP servers do.

`excerpt.rs` reads the HTML with the tokenizer that [inline parts](#inline-parts)
use. It gives words and line breaks, and no content of styles, scripts, titles
and templates. Hidden text stays, since senders put a summary for the list
there. The characters without a width that pad such a summary are dropped. A single
one inside a word stays, since Persian and compound emoji need it. Alternative texts of images are left out: most mail with images
starts with a logo.

### What an editor gets

`select_sections` returns the same selection as `BodySection` values, without a
display limit. It keeps a plain version that `DecodedBody::text` leaves out
because another section has none. An editor that writes the message back would
otherwise delete text the sender wrote.

Refuse to write the message back when `DecodedSections::defects` is not empty.
It has every defect of the parts that are kept and of the multiparts around
them, such as a missing header separator or bytes that are invalid in the
declared charset. Of a version that is gone, only a cut counts, since a file can
be missing there.

A version that a later alternative replaced is gone in both. Its parts say
nothing about the version that replaced it, so a fragment of it never becomes
the plain text of the newer HTML.

### Files and resources

A plain or HTML part with a file name, or with an `attachment` disposition, is
never part of the body. Whether it is listed follows the rules below, as for
any other part outside the body.

Files stay wherever a sender put them, such as a CSV report inside an
alternative that a later one replaced. A file is one of these:

- a part with an `attachment` disposition, or any part below a multipart that
  has one
- a named part with no disposition and no Content-ID, except a `text/calendar`
  invitation
- a multipart with content that was not taken apart. It has no boundary or no line
  that is a delimiter of it, an unknown transfer encoding, or a depth or count
  over the limit, or a provider did not read it. Since it can hold a file, it is
  never inline, whatever its disposition.

Every other part outside the body belongs to the versions it stands beside,
such as an image, or a named text part with an `inline` disposition. The
resources of a `multipart/related` belong to its HTML, or to its plain text
when the root has no HTML. They are listed when their version is part of a
section, and go when a later alternative replaces it. When an alternative has
no body at all, they are listed too, so that the user sees they are there.
Text inside a related resource is never the message.

`DecodedBody::attachments` has each occurrence once, in message order. Two
documents can use one Content-ID, and the list does not say which one a part
belongs to.

#### Damaged files

A user who opens a damaged file expects a warning, and none on the files beside
it. `DecodedAttachment::damaged` is true in these cases only:

- No delimiter ends the part. It is the last child of an unclosed multipart, or
  the whole message at the input limit. With `PartCountExceeded` on the
  multipart a left out part follows, and its delimiter ends the last child.
- The part or a multipart around it is in doubt, so the bytes can be wrong:
  - `MalformedBase64`: a skipped character is gone and shifts the ones after it,
    and a file can come out empty.
  - `UnknownTransferEncoding`, `ConflictingTransferEncoding` or
    `FoldedTransferEncoding`: the bytes can still be encoded.
  - `HeaderBlockTooLarge`: the lost end of the header could name an encoding.
  - `MissingHeaderSeparator` with `MalformedHeaderLine`: the content follows the
    header without a blank line, and the parser took it for a part of the header.
    Content that reads as a header field is not noticed. Without a malformed line
    the part is an empty one, which needs no blank line (RFC 2046 section 5.1.1).

`MalformedQuotedPrintable` does not count, for a file or for text. The decoder
keeps a malformed escape as it is written. The usual cause is a URL with a bare
`=` in a footer that a mailing list added to healthy text, and a user who is
warned about all of those stops reading the warning. `transfer_outcome()` is
there for a stricter consumer.

A container that the parser did not take apart, or a forwarded message that is
damaged inside, is no case of its own. Its bytes are all there.

#### Parts a provider keeps elsewhere

A provider that parses the message itself can hand out a part as an id instead
of its bytes. In a tree built from such parts, `PartBody::External` stands for
it. The user cannot know where the bytes are, so the selector treats it as the
leaf it stands for.

Load the text before selecting:

1. Ask `missing_body_mut`, or `missing_sections_mut` for an editor. They return
   the parts to load, and never a version that nobody is shown.
2. Put the bytes in each as a `Leaf`, or `PartBody::Unavailable` if they cannot
   be had.
3. Ask again until nothing is missing. An older version can take over from a
   [lost one](#lost-versions), and its text can be external too. If you ask after
   each part, you load nothing that a loss you know of has made useless.

A reader is asked for the whole text, also past the display limit.

Text that was not loaded reports `MissingBody`. The plain form is then `None`,
and the HTML form leaves the part out. A listed file has its id in
`AttachmentContent::External`.

`PartBody::Unavailable` keeps the place of a part, such as the root of a
`multipart/related`. It reports `MissingBody` where it is text of the message, and
both forms leave it out. It is never listed as a file, since only a file that is
empty may look like one.

#### Inline parts

`DecodedAttachment::inline` follows the disposition. A part without one is
inline if the HTML shows it. A client can hide inline parts from its list of
files, so a reference counted by mistake would hide a file that the user never
sees. A missed one only lists a picture twice. `cid.rs` therefore reads the HTML
with a tokenizer and counts a `cid:` URL (RFC 2392) only where HTML loads
something to show:

- the image, media, frame, object and background attributes, `srcset` and
  Outlook's VML pictures
- a linked stylesheet
- `url()` in a `style` attribute or element

Text, comments, scripts, templates and links do not count.

A reference names one Content-ID: the percent-decoded one if a listed part has
it, otherwise the literal spelling, since senders also leave the encoding out.
The case of the id counts.

A disposition on the root multipart, or a `name` on any multipart, hides
nothing, since it would leave the user a blank message.

## Address parsing

`src/address.rs` holds the workspace's only address-list grammar: a
tokenizer (atoms, quoted strings, nested comments, domain literals, the
specials) under a structural parser that knows phrases, angle addresses and
groups. List separators and group colons count only outside quoted strings,
comments, angle addresses and domain literals. Display phrases are decoded
with quote context: a quoted string is unescaped and never RFC 2047 decoded
(RFC 2047 section 5); runs of unquoted words are. The addr-spec is kept as
written: quoted local parts retain their quotes, spaces, tabs, colons and
quoted-pairs. Whitespace between local part, `@` and domain is a rejection.
These policies apply to that one parse:

- **Tolerant** (`parse_address_list`, `HeaderMap::addresses`): accepted
  mailboxes only.
- **Reading** (`read_address_list`, `HeaderMap::read_addresses`): the same, and
  whether the field names somebody else, so that a client can warn the user. IMAP
  and Gmail show the addresses of a message this way. The `HeaderMap` form also
  counts what the grammar cannot see: a skipped line right after the field, which
  can be the rest of the list, a field cut at the header limit, whose last
  address is dropped because a part of an address can be somebody else's, and an
  address with octets that are not UTF-8. Such an octet in a name is no loss.
  Never submit to these addresses.
- **Checked** (`parse_address_list_checked`, `HeaderMap::addresses_checked`,
  `submission_envelope`): `Result<Vec<Address>, Vec<String>>`; any rejected
  mailbox makes the whole result an error holding the original rejected
  items, never a partial recipient list. Empty lists and empty groups
  succeed. Recovery that keeps every mailbox and its multiplicity is not a
  rejection: a closed group missing a following comma, a `;` that closes no
  group, an empty list element, or a comment around an addr-spec. An unclosed
  group and a colon after a complete addr-spec are rejected. The send queue
  needs incomplete address syntax to surface as a local correction.
  Unsupported syntax must be treated as a rejection, not evidence that the
  mailbox is invalid.
- **Strict** (`parse_mailbox_list_strict`): the grammar for a field that is
  constructed and then emitted as written, used by bifrost-smtp's `Mailbox`
  and `Mailboxes` `FromStr`. All or nothing. Any recovery, group, comment,
  control character or whitespace inside an addr-spec (a quoted local part
  included) is an error, because the writer cannot carry it faithfully.
  Phrases may hold UTF-8, obsolete dotted words (`K.`) and encoded words; an
  empty value is an empty list.

Comparing two mailboxes goes through `parse_addr_spec`, which takes a value
that must be exactly one bare addr-spec (checked grammar, no display name,
no list) and returns an `AddrSpec`: the local part with a whole quoted-string
unquoted and its quoted-pairs resolved, the domain as written, and whether
the local part was quoted. `AddrSpec::same_mailbox` compares the local part
exactly (RFC 5321 section 2.4 leaves its case to the receiving host) and the
domain ASCII case-insensitively, so `"alias"@x` and `alias@x` are one mailbox
(RFC 5322 section 3.4.1). The parsed list keeps the spelling as written; the
key exists only for comparison. JMAP identity matching and read-receipt
recipient deduplication compare through it; JMAP own-address discovery uses
it only to keep values that are one addr-spec.

Both phrase writers (`format_address` here and smtp's `Mailbox` `Display`)
quote a literal name containing `=?`, so it reads back as written rather
than decoded.
The `parse_address_list` and `addresses` conveniences return only accepted
mailboxes. IMAP submission uses the checked forms through
`submission_envelope`. `HeaderMap::parse` accepts a standalone header
block, unfolding continuations and preserving repeated fields in wire order.
Unfolding follows RFC 5322 section 2.2.3: only the CRLF is removed, and the
continuation line's whitespace stays in the value, so a quoted local part or
a quoted MIME boundary folded before a run of spaces reads back with every
space. Only the first line's leading whitespace is trimmed. A skipped
malformed line ends the current field, and orphan continuation lines are
skipped. Full MIME parsing reports a `MalformedHeaderLine` defect in either
case. Invalid UTF-8 octets in field values map individually to Unicode
U+0080 through U+00FF for display alongside valid UTF-8. Checked address
reads refuse a field containing such octets. The caller of `HeaderMap::parse`
bounds the input, since it applies no header-size limit itself.

## Header decoding bounds

Header decoding is bounded on two independent axes. `ENCODED_WORD_SCAN_LIMIT`
(998, the RFC 5322 line limit) caps what a SINGLE RFC 2047 candidate may scan,
so an overlong word is never recognized and is echoed verbatim.
`DECODED_OUTPUT_LIMIT` (64 KiB) caps the TOTAL decoded output of one
`decode_encoded_words` call, because chained in-window words in a legacy
single-byte charset expand about 2.2x with base64 contraction already applied.
Past the total cap the remaining words are emitted verbatim rather than
truncated - the RFC 2047 Section 6.3 display rule for a word the decoder will
not decode - so no bytes are lost and output stays under the cap plus the input
length.

## Message-ID extraction

`HeaderMap::message_ids` extracts nonempty structural angle-delimited
identifiers across all occurrences of a header, preserving order and ignoring
angle brackets inside quoted strings, nested comments and no-fold domain
literals in strict IDs. The free function
`first_message_id(raw)` borrows its result from the raw value, uses the same
scanner and retains a trimmed bare-value fallback when there is no structural
opening angle bracket. Empty or unfinished structural brackets do not become
bare identifiers. For outbound correlation, `HeaderMap::submission_message_id`
returns the structural ID when all recognized IDs agree. It checks every
structural token and any field containing a bare `dot-atom-text@dot-atom-text`
value for conflicts, and refuses invalid UTF-8 in any Message-ID field.
`HeaderMap::bare_message_id` returns a bare dot-atom ID when it is the only
Message-ID field. Draft finalization can wrap it in brackets, and raw sends
can correlate to it while preserving its spelling on the wire.

## Submission envelope

`HeaderMap::submission_envelope` checks every From, Sender, To, Cc and Bcc
address and returns an optional reverse path plus ordered recipients. For one
author, From wins over Sender: an enterprise user sending on behalf of a
shared mailbox expects bounces at that mailbox rather than the delegate.
Without From, Sender wins; without either the caller chooses its default
(IMAP's configured address) or SMTP's null reverse path (header-derived SMTP
`Envelope`). Multiple authors require one Sender and use it as
the only unambiguous reverse path. Multiple Senders are refused. Unsupported
addresses and missing recipients are refused without dropping any address.
A malformed physical header line also fails submission. An enterprise user
expects the send queue to surface ambiguous routing before delivery.
SMTP header conversion and IMAP raw/draft submission share this owner. The
recipient rule itself is `bifrost_types::compose::validate_send_recipients`.
`SubmissionEnvelope::from` is `Option<Address>`, and `None` there means
exactly the null reverse path (`MAIL FROM:<>`). The renderer always fills
it; IMAP leaves it empty only for a read receipt. SMTP's `Submission` sends
whatever it is given and does not inspect the payload.

`HeaderMap::resent_submission_envelope` is the resend rule, and only IMAP's
raw send calls it; `submission_envelope` stays original-only, so SMTP's
header-derived `Envelope` (whose `Headers` can hold only one field per name
and whose builder strips only `Bcc`) never routes from resent fields. It
returns `None` unless the block carries one of the seven RFC 5322 section
3.6.6 resent fields. Otherwise the newest set (sets are prepended) is every
one of those fields from the first up to the next trace field (`Received`,
`Return-Path`), other fields between them skipped; field order inside a set
is open, so a set repeating a name is two sets with no trace field between
them and is refused rather than split. Each older trace-separated set must
hold its own nonblank `Resent-Date` and `Resent-From`, or the trace field is taken to
split the newest set and the message is refused. The newest set needs a
nonblank `Resent-Date` (not parsed: it routes nothing) and a `Resent-From`, follows the
From-over-Sender author rule, and must name a recipient; this resolver does
not read the original address fields. An enterprise
user can correct a routing error but cannot recall a delivery to an earlier
resend's recipient.

`HeaderMap::read_receipt_recipients` is the read-receipt rule: a top-level
`multipart/report` whose `report-type` is `disposition-notification` (RFC
8098) or `global-disposition-notification` (RFC 6533) is a receipt, sent with
the null reverse path RFC 8098 section 3 asks for so it never bounces to
someone who did not ask for mail, to its own To/Cc/Bcc deduplicated by
mailbox with the first address kept. The type is the tolerant
`parse_content_type` reading, so RFC 2231 continuations and quoting count.
More than one `report-type`, a `report-type` in RFC 2047 encoded-word form
(which readers split on; judged on the value resolved without RFC 2047
decoding, refused when it holds a word that decodes to something else, so a
quoted-pair, RFC 2231 sections or an extended value cannot hide the word), a
receipt beside
a second Content-Type field,
a malformed header line, and recipients that do not parse, are not mailboxes
or name nobody are errors, since each would let a reader's choice decide
whether the path is null or who receives it. IMAP's raw and draft
submission use it ahead of `submission_envelope`, and JMAP's raw lane uses it
to build its explicit EmailSubmission envelope; there is no second copy.

`split_header_block` is the one header/body split for submission: the first
empty line terminated by LF or CRLF, mixed endings tolerated, a leading empty
line meaning no headers, no separator meaning all header block, and a lone CR
ending the input not a separator. It returns the header (last terminator
kept), separator and body as borrowed slices. IMAP's raw and draft submission
and finalization, JMAP's raw lane, the draft header splice, Gmail's draft Date
replacement, and the wire-requirements scan's per-entity split all go through
it, so the read-receipt
rule and the envelope never see different header blocks of the same bytes per
provider. The tolerant parser shares its scan, differing only in taking that
final lone CR as the separator (and reporting `MissingHeaderSeparator`).

`generate_message_id` owns fresh ids, written into the bytes: the renderer's
for composed messages, IMAP `draft_send` finalization's for a draft carrying
none, JMAP's draft replacement, and IMAP's local correlation token. It takes
candidate addresses in preference order (the author, then the account
default) and uses the first that parses as one addr-spec and has a usable
domain, else `localhost`. The shared `message_id_domain` rule accepts an
ASCII `dot-atom-text` unchanged. It accepts a non-ASCII domain as its IDNA
A-label spelling only when conversion succeeds, the result is ASCII
`dot-atom-text`, and decoding it reproduces the original domain exactly.
This keeps the selected mailbox's identity in a relay-safe identifier.
An address literal or a spelling that needs case folding, character removal,
or other mapping falls through to the next candidate. The SMTP builder
applies the same rule. The left-hand
side is 128 random bits, so clients sharing a mailbox domain, or falling back
to `localhost`, do not collide.

## Renderer

`send_request_to_rfc5322` (send) and `render_rfc5322` over a borrowed
`ComposedMessage` (drafts, Google's `MailDocument`) emit a UTC `Date` first
header (on a send, `SendRequest::origination_date` resolved through
`SendRequest::resolve_origination_date`: floored to the UTC second, years
`1900..=9999`, else the current second), RFC 2047 display names and Subject, text/html/`multipart/alternative`
bodies with a `multipart/mixed` wrapper for inline attachments, and a
sender-domain `Message-ID` (never a machine hostname), unless the send
carries a caller-chosen `SendRequest::message_id`, which
`send_request_to_rfc5322` validates and writes verbatim in one bracket pair.
`message_id::validate_message_id` applies RFC 5322 section 3.6.4's non-obsolete
grammar with the UTF-8 extension from RFC 6532 section 3.2. Supply a dot-atom
before `@` and a dot-atom or no-fold literal after it. The send journal uses
that spelling to find the message after an ambiguous send.

`ComposedMessage::body` is a list of `BodySection`. Sections and attachments
stand side by side in the `multipart/mixed`. A section with both versions is a
`multipart/alternative`, and one with nothing in it is not written. When its
HTML version has several parts, they form a mixed of their own, and a plain part
among them is written as HTML. As `text/plain` it would read back as a section
with a text version, and the next edit would treat it as one. Inside an
alternative, the algorithm RFC 8621 section 4.1.4 suggests to JMAP servers also
drops the HTML that follows a plain part, so a recipient would miss the message.

`References` is written by `write_references`: each entry as exactly one
`<id>` (a bare `a@b` is bracketed, `reference_id` strips one matched pair from
a bracketed one), joined by one space and folded only at those spaces, never
inside an id. The References reader and writer are one contract, both in
`bifrost_types::message_id`. `parse_references` (reached here as
`HeaderMap::references`) reads the RFC 5322 `msg-id` grammar with its obsolete
forms: it yields each id CFWS-free (comments and folding whitespace around
words removed, quoted strings and domain literals kept as received, so
`<"case 42"@acme.no>` is one id, and a legacy `<12345.abc>` with no `@` is
read as its left side), skips decoys inside quoted strings and
comments, and drops a bracketed candidate that is not one id while reading
the rest. `reference_entry_fault` accepts exactly that spelling and refuses
anything else (blank, only brackets, unquoted whitespace, a comment, a lone
bracket, a control character other than a tab in a quoted string, an id too
long for one folded line); the reader drops what the writer would refuse, so
every id a bifrost reader yields can be written back. A user replying to a
message with a quoted-local-part id expects the reply threaded like any
other. A refused entry fails here as `Request(Malformed)`; every provider's
References writer applies the same rule first, before any I/O, as
`InvalidArgument` field `references` with its own operation and protocol, so
this refusal is the backstop for direct renderer callers. In-Reply-To is one
caller string and is not held to it. Text parts are
canonicalized to CRLF line endings and a nonempty text ends in CRLF, both
before encoding, then take the shared chooser (7bit, quoted-printable or
base64; never 8bit, since no composition path has negotiated 8BITMIME), so
the decoded text does not depend on the chosen encoding. Attachments are
opaque, never canonicalized, and encoded as their media type permits
(`entity::MediaTypeEncodings`, the table `bifrost-smtp`'s builders use): a
type that permits base64 is base64; `multipart/*`, ordinary `message/*`
(a forwarded `.eml` is `message/rfc822`) and the 7bit-only `message/*`
types are emitted as their original bytes in 7bit when those are already
legal 7bit, and never 8bit, since a draft may later go out through a relay
without 8BITMIME. The declared type is read through the outbound media-type
grammar (below), so a comment or folding classifies by the essence a
recipient reads, and is written back in canonical spelling. A declared `name`
is the caller's and is kept (in `message/external-body` it names the file to
retrieve); the file name is added as `name` only when none is declared. A `multipart/*` attachment must
carry one plain legal boundary and no `boundary*` form, the framing rule
bifrost-smtp's opaque multipart doors apply too. Unlike those doors, the
renderer then walks the bytes (`wire::opaque_entity_sendable`, at a depth
that reserves room for the renderer's wrappers) before sending them natively:
under the one conforming RFC 2045 / 2046 reading every exposed entity has at
most one Content-Type (parsing under the outbound grammar) and one
Content-Transfer-Encoding (exactly one of the five tokens, permitted by its
media type, and within 7bit; base64 and quoted-printable entities are opaque);
every exposed multipart opens at least one part, closes, and has no line in a
part that starts with its delimiter; a `multipart/signed` has two parts, a
`micalg` and a second part typed as its `protocol`, a `multipart/encrypted`
two parts with the first typed as its `protocol` (RFC 1847); and the DATA
gate's [wire validation](#wire-requirements) accepts every reading without
requiring BINARYMIME or SMTPUTF8. The promise is structural, not cryptographic.
The entity bound applies per attachment. Attachments that pass individually
can together exceed the message bound and cause a refusal at DATA.
A recipient keeps a natively
readable forward or a verifiable attached signature when the bytes support
one, and the file otherwise.
Otherwise, and whenever the declared type does not parse, lacks that framing,
fails that walk,
or cannot be written beside its `name` within 998 octets, the part goes as
`application/octet-stream`, base64, filename kept: a user forwarding a
saved message expects the recipient to get the same file, which neither a
refused send nor base64 `message/rfc822` delivers. An attachment Content-ID
must be one unbracketed RFC 5322 identifier with the RFC 6532 UTF-8
extensions. A single dot-atom such as `logo` is also accepted and kept
verbatim so a forwarded image still matches its existing `cid:` URL.
The renderer adds angle brackets. Missing IDs emit no field, and supplied
values outside the accepted grammar fail as `Request(Malformed)`.
Payloads stay 7bit-clean. The header writer keeps an internationalized
Content-ID raw, and a child's header section is octets of its
parent's body, so a multipart wrapper with such a descendant declares
`Content-Transfer-Encoding: 8bit` while the child keeps its own label. Refusing
the identifier would fail a forward of an inline image the sender gave an
internationalized cid; the raw header already makes the send need SMTPUTF8,
whose servers must offer 8BITMIME, so the label costs nothing more. Root termination (shared `terminate_root`): one CRLF is
appended only when the serialized entity does not already end in one (after
a multipart close delimiter or a base64 payload), where it is wire framing
and never decoded content. The send path strips `Bcc:` from the wire body
and returns a separate Sent copy that keeps it; both are serialized from one
prepared entity, so they share boundaries and encoded parts and differ only
in the header block (and, for a Bcc-only send, the wire body's
`To: undisclosed-recipients:;` placeholder). Rendering
has no account identity and stamps `Protocol::Unknown`; account boundaries
stamp their protocol when propagating renderer failures.

`write_header` and `HeaderValue` own structured outbound header encoding.
The renderer uses address lists, message-id lists, unstructured text and
parameterized MIME values. Folding prefers 78 octets (76 for encoded words)
and, for every grammar except `Unstructured` and `Raw`, occurs only at
structural whitespace, never inside a quoted string or angle address. Those two
declare no structure, so they fold at any ASCII whitespace. Caller CR/LF is sanitized before writer-owned folds are added.
Long or non-ASCII phrases and long indivisible ASCII unstructured words use
RFC 2047; attachment parameters use UTF-8 RFC 2231 continuations when non-ASCII
or too long for a short quoted value. Small ASCII parameters remain escaped
quoted strings. The 998-octet hard limit includes the header name and folding
whitespace: an indivisible addr-spec, message-id or other structured token
that cannot fit fails as `Request(Malformed)`. Enterprise send queues must
report an unrepresentable value rather than submit a line a relay may truncate.
`format_address` remains a value-formatting convenience; `write_header` owns
physical-line enforcement.

Control octets (C0 other than HTAB, and DEL) never reach the wire raw:
unstructured text and phrases encode a word holding one, and structured
values (`MessageIds`, `Structured`, a parameterized value token, an
addr-spec) refuse it as `Request(Malformed)`; a parameter value holding one
takes the RFC 2231 path.

Three variants exist for the SMTP builder's needs. `Structured` is ASCII
emitted verbatim and folded at whitespace outside quotes and angle brackets,
never encoded, with controls and non-ASCII refused (Content-Type, URL lists,
a minted date). `Raw` is the caller's own wire spelling for a grammar the
caller did not declare: legal wire text (printable ASCII and WSP, CRLF only
as a fold before WSP, every line within 998 octets including the name) is
emitted byte-for-byte with no trim or inserted fold; otherwise words holding
non-ASCII or control octets become encoded words and the result folds at
78, while an ASCII word is never encoded, so one past 998 octets is refused.
`PreEncoded` validates the same framing and refuses rather than normalizes.

`PhraseList` encodes Keywords phrases independently, separating commas only
outside quoted strings and nested comments. Quoted-pairs are decoded before
phrase encoding. ASCII comments retain their grammar; controls and non-ASCII
in comments are refused. `ListId` encodes an optional display phrase, keeping
its required ASCII angle-bracketed dot-atom identifier structural. Empty list
items, unfinished syntax and invalid identifiers fail locally. Long phrases
encode; an identifier too long for a physical line fails.

`bifrost-smtp`'s `message` builder writes every header through
`write_header` (see `reference/smtp/message.md`), and mints its Date with
`format_rfc5322_date`. Envelope derivation is shared as well (its
`Envelope::try_from(&Headers)` delegates to `submission_envelope`), and so
is MIME entity serialization (below).

## Editing a stored message

`edit.rs` changes a stored raw message and copies what the edit does not touch.
Gmail and JMAP draft saves share it. Each function takes a whole message and
returns one:

- **`splice_headers`** drops and adds top-level fields. Every other field keeps
  its octets and order, with CRLF line endings, and the body is not touched. A
  block that can't be read without a guess is refused: a leading continuation
  line, a line that is no field, or no field at all. `patched_header_fields`
  writes what a `DraftPatch` sets.
- **`FieldEdit`** says which stored fields a save drops. The provider resolves the
  sending identity first, and writes the Date and the Message-ID.
- **`replace_body`** writes the body again and copies the stored files, or
  replaces them with a list. The `Content-*` and `MIME-Version` fields are those
  of the new body, and the rest stay. `stored_sections` gives an editor the text
  to start from, and refuses text that is damaged.
- **`replace_files`** replaces the files that `select_sections` lists.

### Fields a save drops

Any edit that writes something drops the patched fields and these:

- **Date and Message-ID**, which are those of the earlier version.
- **DKIM and ARC signatures**, which the edit breaks. An Outlook user expects the
  draft to be saved all the same.
- **Trace fields, `Authentication-Results` and `Resent-*`**, which say how an
  earlier version was delivered.

When the address in From changes or is cleared, `Sender` goes too, since it names
the agent of the old author. A receipt request (`Disposition-Notification-To`) that
named the old author names the new one: an Outlook user expects the receipt where
the mail is from. Without a new author it goes, because a later save could not tell
whom it named. One that somebody sent to another address stays. So does one where
the request or the old From is not a single field with a single mailbox.

### Replacing the files

A client sends the whole list back, so most of it is usually unchanged. A listed
file that equals a requested one in name (as a reader sees it), type, Content-ID,
role and bytes, and in each parameter that the requested type states, keeps its octets, its own header
fields and its place. Otherwise a user who adds a PDF would lose the logo in a
`multipart/related`, where some readers look for it only. The rest goes as
follows:

- **Another picture**: a file that differs from an old one in its bytes only takes
  its slot, if it is an inline resource of a `multipart/related` with a Content-ID
  that no other listed or requested file has. The slot can't be the root of that
  multipart or be inside an attached one.
- **Other old files** are cut out with their delimiter lines, and with a container
  that is left empty. Boundaries, preambles and epilogues stay.
- **Other new files** become the last parts of a `multipart/mixed` root. Any other
  root becomes the first part of a new one, with its `Content-*` fields. A
  Content-Disposition on a root multipart is left out, since it would make a file
  of the message. A root is also wrapped when its label or its boundary does not
  allow for the new part.

The parts are cut where the parser split them (`parse::multipart_segments`). The
result is parsed again, and the sections and files have to be the expected ones.

Some structures can't be edited in place: a signed entity that loses a file, a
multipart in base64, a message with nothing left in it, or a result that reads
differently. The message is then written again, as by `replace_body`, from the
sections it has and the requested files. A version that a later one replaced goes
with that. A user who attaches a file expects the draft to be saved, and the edit
breaks the signature anyway.

Damaged framing is refused, and so is damaged text if it would be written again.
Text that stays in place can be damaged, and so can a file, since nobody reads
them.

### Copying the files

`replace_body` copies a stored file as a part: its header fields, such as the
charset of a CSV file, and its octets. The same goes for a file in the list that
equals a stored one, and the files take the order of the list. Some files are
files only because of their place, such as a text below an attached multipart or
beside the HTML in a `multipart/related`. Such a file gets a Content-Disposition, and a hidden one without a name gets a name, or
it would read as text of the message. Files in a multipart in base64 are copied
out of it, unless that encoding is damaged.

## Outbound media types

`media_type::MediaType` is the one outbound Content-Type grammar, used by
`bifrost-smtp`'s `ContentType` (and through it both multipart builder paths
and the raw-body freeze) and by the renderer's attachment classification. The
tolerant inbound `parse_content_type` cannot serve: it recovers from
malformed input and resolves RFC 2231, while an outbound value must be
refused when malformed and must keep its RFC 2231 sections literally, since
they are what the recipient decodes.

- Accepted: comments and folding white space between tokens (a CRLF before
  WSP is dropped and the WSP kept, so an HTAB inside a quoted value stays),
  quoted strings with quoted-pairs, empty quoted strings, RFC 2231 extended
  and sectioned parameters (validated, never decoded).
- Refused: non-ASCII and controls, a bare CR or LF, an empty type or
  subtype, a trailing `;`, a parameter without a value, a duplicate name
  (case-insensitive), and an RFC 2231 family that could resolve two ways: a
  repeated or missing section index, or more than one representation (plain,
  unsectioned extended, sections). RFC 2231 gives no precedence between a
  plain and an extended value and readers differ, so `charset=a;
  charset*=..''b` could be decoded either way. No parameter is exempt, not
  even the customary `name` fallback pair, since `name` selects the file
  `message/external-body` retrieves. A reader resolving an ambiguity
  differently from us would read a different value than every check here read.
- Written canonically: lowercase type, full subtype (`+suffix` kept),
  names and `charset` value (charset names are case-insensitive; every other
  value keeps its case); a plain value as a token when it is one and a quoted string
  otherwise; an extended value as written. Each parameter is its own folding
  unit. A single assignment too long to fit a 998-octet line with its `;` is
  refused where the header is written, not given a second folding rule.
- `with_boundary` replaces the whole `boundary` family with one plain
  boundary placed first, so a re-roll replaces one bounded unit.
  `without_family` drops a whole RFC 2231 family.
- `multipart_boundary` is the framing rule every door that does not frame
  the bytes itself shares: exactly one plain legal RFC 2046 boundary
  (`is_boundary`) and no `boundary*` form.

## Entity serialization

`bifrost_mime::entity` is the one outbound MIME entity serializer, used by
the renderer and by `bifrost-smtp`'s builder. It sits below both
composition interfaces; each composer keeps its own model and policies.
Three layers, each with one owner:

- Encoding. `choose_encoding` takes `EncodingInput::Text` or `::Bytes`; the
  distinction is load-bearing (non-ASCII bytes are opaque and choose base64
  even when they happen to be UTF-8, text may choose quoted-printable or
  8bit) and must not be recovered by trial UTF-8 decoding. The chooser never
  picks `binary`, and re-encodes any line from 76 octets on. Whether a
  caller's literal `7bit` / `8bit` request is legal is a separate question,
  answered by `encoding_fits` from the wire rules alone (lines within 998
  octets before CRLF, no NUL, no bare CR, a bare LF only in `Text`, ASCII
  for `7bit`), never from the chooser's preference. `OutboundEncoding` is separate from the inbound
  `TransferEncoding`, whose tolerant `Unknown` is never an outbound choice.
  `encode_payload` is pure and never rewrites line endings: quoted-printable
  runs in text mode (an existing CRLF is a hard break, a bare CR or LF is
  escaped), so decoded octets always equal the input. Text canonicalization
  (`canonicalize_text_crlf`: a CR before every bare LF, bare CR kept) is a
  separate step a composer applies only to input it knows is text. A
  composer encodes once and stores the bytes; nothing re-encodes later.
- Framing. `MimeEntity` (static dispatch, a homogeneous tree) exposes its
  header fields (each with its CRLF, without the separator) and a body view:
  `Encoded` payload bytes or a `Multipart` with its boundary and children.
  `write_entity` writes the header fields, the separator, and then either the
  payload verbatim or, per child, `--boundary CRLF`, the child and a CRLF,
  ending with `--boundary--` and NO trailing CRLF. The CRLF before a
  delimiter belongs to the parent and is never merged with a CRLF a child
  payload ends in (that one is content); nesting therefore adds no blank
  line. Root termination is applied after `write_entity`, never by it,
  because a CRLF after a 7bit or quoted-printable leaf is decoded content.
  Both composers terminate a line-oriented root through the shared
  `terminate_root` (one CRLF, only when the output does not already end in
  one), and an opaque `binary` root is left unterminated: BDAT delivers it
  length-delimited, so an added CRLF would be two bytes of the payload.
- Boundaries. `mint_boundary` gives 40 hex characters from the OS random
  source. `contains_delimiter(entity, boundary)` scans exactly what
  `write_entity` emits for an entity (start of buffer or after CRLF, prefix
  match), so nested delimiters and opaque pre-encoded payloads are covered
  and collision checking, DKIM signing and delivery read one definition of
  framing. Every boundary is checked against every child and re-rolled on a
  collision; no encoding is trusted to make a collision impossible.

## Wire requirements

`scan_wire_requirements` reads what a serialized message demands of the SMTP
transaction: raw UTF-8 in any exposed header section (`SMTPUTF8`) and a
`binary` declaration on any exposed entity (`BODY=BINARYMIME`). "Exposed"
means what a receiver walks on the wire: multipart parts and identity-encoded
`message/rfc822`, `message/global` and `message/global-headers` bodies; an
encoded `message/*` part is opaque. It is bounded in depth and entity count
and returns `Unclassifiable` past the bound rather than a partial answer, since
an unread part could hide an all-ASCII binary declaration.

On every send path bifrost-smtp uses `validate_wire_message`, which shares
that scan and checks exposed headers for UTF-8 and text framing. Text
framing excludes NUL, bare CR or LF and lines over 998 octets. It applies
to the whole message unless a declaration or transport option selects
BINARYMIME. See [SMTP message requirements](smtp/protocol.md#requirements-read-off-the-message-bytes).

For each exposed entity, `validate_wire_message` checks every recognized
transfer label or MIME default against each Content-Type reading. It uses
the builders' `MediaTypeEncodings` table before treating an encoded body as
opaque. A base64 multipart hides its delimiters and fails with
`ForbiddenTransferEncoding`. A base64 or quoted-printable `message/global`
stays opaque.

Even on BINARYMIME, each exposed body must fit its transfer domain (RFC
2045 sections 6.1, 6.2 and 6.4). The `8bit` domain requires text framing.
The `7bit` domain also requires ASCII, including the encoded bytes of
base64 and quoted-printable bodies. The scan checks the wire domain
without decoding those bodies. A container's body includes its children's
headers. Each child declaration must fit the container's domain even
when the current payload is ASCII.

Nested entities and messages with MIME-Version default to `7bit`. A raw
root with neither MIME-Version nor a transfer label keeps the transport's
octet rules (RFC 2045 section 4). This lets callers send legacy messages
without rewriting them. When labels repeat, the bytes must satisfy every
recognized label, so a binary declaration can't excuse malformed text.

The scan classifies the union of every structure a receiver could read an
entity as, since a reading it skipped could hide a `binary` declaration and
walking an extra one only reaches the entity bound sooner (a refusal, never a
false clearance). For each Content-Type field (duplicates included) it takes
the outbound grammar's reading where that parses, the tolerant reader's, every
literal `boundary` parameter (a plain value beside a conflicting `boundary*`),
and, for a boundary shaped like encoded words, its RFC 2047-decoded spelling
too, which a non-conforming receiver may delimit on. Every
Content-Transfer-Encoding field counts: any `binary` needs BINARYMIME, any
identity reading exposes the body. Comments are read as comments throughout
(`multipart/mixed (x); boundary=b (y)`, `8bit (z)`). Each reading rescans the
body unseen by the entity count, so a multipart with more than eight subtype or
boundary readings, or a sectioned boundary repeating an index (no reading
every receiver shares), is `Unclassifiable`.

## Parameter reading

`parse_content_type` and `parse_disposition` tokenize comment-aware: outside a
quoted string, a parenthesized run is an RFC 822 comment and a separator (a
`;` inside it ends nothing), in the type, the names and every parameter value
except the unquoted human-text `name` and `filename` families, which keep a
parenthesized run verbatim because broken senders leave `report (1).pdf`
unquoted. Either way a `;` inside a parenthesized run starts no parameter, so
text in a file name cannot forge or swallow a `boundary`. A comment never
joins fragments (`bi(x)nary` is not `binary`).

`decode_rfc2231_params` treats section 0 alone as the RFC 2231 initial
section, the only one whose `charset'language'` prefix is split off; a later
encoded section is percent-decoded only, and an illegal prefix there stays
literal. A family counts as decoded (it supersedes a plain fallback and skips
RFC 2047) when any incorporated section was encoded, whether or not the
charset label was empty. The `boundary` parameter is never RFC 2047-decoded:
a delimiter is its literal value. `ContentType::boundary_spellings` gives the
literal and, for an encoded-word-shaped boundary, the decoded spelling. The
inbound tree parser and the wire scan split through one walker
(`wire::split_segments`). The parser takes the first reading that opens a part:
literal under RFC 2046 delimiters (optional `--`, then only space or tab),
decoded spelling under them, then each spelling under lenient delimiters
(`--b` plus any run of whitespace or `-`). A malformed line such as `--b-`
or `--b---` therefore never opens or closes a multipart that has conforming
framing, and a decoy never overrides a conforming delimiter; the lenient
readings only recover a broken sender's content when nothing conforms, since
a user expects that content shown rather than an empty message. Only in that
recovery case does the tree see parts the wire scan does not.

The parser takes a part's file name from these readers with no second RFC 2047
pass. It is the disposition's `filename`, or the type's `name` if
`bifrost_types::attachment_file_name` leaves nothing usable of the first. See
"Hydration and blobs" in `reference/types/mail.md` for that rule.

## File map

```
crates/mime/src/
  lib.rs        public surface
  body.rs       BodySection, the body model of composers and draft editors
  charset.rs    legacy charset decoding (encoding_rs)
  cid.rs        which Content-IDs an HTML document shows
  edit.rs       edits of a stored raw message: header splice, files, body
  entity.rs     outbound transfer encoding, framing and boundaries
  excerpt.rs    the text of an HTML document, for an excerpt
  header.rs     HeaderMap, address-list parsing, submission envelope, dates
  limits.rs     MimeLimits and Defect hostile-input bounds
  media_type.rs strict outbound Content-Type grammar and canonical writer
  params.rs     Content-Type / Content-Disposition, RFC 2231 parameters
  parse.rs      tolerant MIME tree parser
  render.rs     outbound renderer, Date and Message-ID minting
  select.rs     body and attachment selection
  transfer.rs   base64 / quoted-printable transfer decoding
  wire.rs       scan_wire_requirements: SMTPUTF8 and BINARYMIME needs of serialized bytes
  words.rs      RFC 2047 encoded-word decoding
  writer.rs     structured outbound header encoding and folding
```
