# Bugs - design hunt, November 2026

Defects the design-hunt hunters turned up on the way. They were not what the
hunt asked for; they are the findings a resolution loop can land first. Each
entry is the hunters' account, unverified; the fix pass verifies and may find
an entry wrong.

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

Each entry names the hunt scope(s) that reported it. The raw reports are in the
commit that precedes this file's.

## BUG-190 - A Graph subscription row this process does not know still 409s every subscribe for its resource

**Reported by:** the Graph calendar and contact scope discovery work (spar
review); narrowed by the shared-row fix.

A row the `WebhookStore` cannot see (a crashed previous process, a create in
this process whose response was lost, or a second factory) makes Graph answer
409 to every create for that resource until it expires, and the subscribe
fails whole-request. The product question is settled (recorded at
`run_subscribe` in `crates/graph/src/account/push/webhook.rs`): under the
single-writer contract, delete the verified orphan and create once more;
adopting is out because Graph cannot take a rotated clientState. The build is
blocked on a live Graph probe: what an Outlook 409 body carries (Microsoft
documents the message naming the existing subscription, in no structured
field), and how `resource` reads back on `GET /subscriptions` for `/me`
against `/users/{id}` and encoded folder ids. Matching on notification URL is
wrong (Graph's duplicate key is resource plus changeType). The build
constraints are listed at `run_subscribe`. No test scripts a create 409 yet;
the useful one (an unresolved duplicate fails the whole request, rolls back
this request's created rows, keeps earlier leases) belongs with the build.

## BUG-211 - The create-then-upload photo two-step has no identity when a create answers without one

**Reported by:** the Graph contact photo upload work (spar lateral).

The consumer-side rule is settled on `ContactCreate`'s doc: an id-less
create is saved with its photo pending, never replayed, and the photo
uploads only once identity is established independently or the user picks
the card. Residue: no automatic identity recovery. For Graph, a candidate is
a per-attempt marker written as a `singleValueExtendedProperties` value in
the create body and queried back by filter; it needs a live probe of the
create and filter round trip. Recovered before `contact_create` returns, the
id rides the existing `Created`; recovered later, it needs a bifrost-types
door.

## BUG-215 - Graph refuses a primary email it may be able to store

**Reported by:** the contact field-violation work (cold review, lateral).

Graph's write mapper refuses any `is_primary` email as `PrimaryUnsupported`,
because `emailAddresses` order is not a documented primacy carrier. Microsoft
documents `primaryEmailAddress` / `secondaryEmailAddress` /
`tertiaryEmailAddress` on the v1.0 contact, apparently writable. How they
interact with `emailAddresses` on create, replacement and clear is unverified
here, and the reader would have to project the same property for a round
trip. If they hold, the refusal could become a write. Needs a live probe
before build.

## BUG-405 - Graph REST ErrorItemNotFound on a shared mailbox may mask denial

**Reported by:** the EWS masked-absence fix (lateral, codex spar). Blocked on
a live probe.

A Graph REST 404 (`GraphSignal::NotFound` through `classify_by_status`) is
`AbsenceEvidence::Unqualified`, so the sync destroy read-back, the Graph
absent-subject skip and the `$batch` 404 skip in `mutation_item_outcome`
settle a message as gone on it. EWS documents `ErrorItemNotFound` for denied
access as well, and is `Ambiguous`; whether Graph REST does the same on a
delegated or shared mailbox (`/users/{id}/messages/{id}`) is undocumented and
unprobed. Microsoft does document a shared-calendar `ErrorItemNotFound` caused
by connection-specific ids, which is a routing hazard rather than denial. If a
probe shows REST masks denial, the REST 404 for a non-primary mailbox should
be `Ambiguous` at the Graph classifier.

## BUG-274 - Graph raw send cannot resume an import whose id was lost

An acknowledged MIME import without a usable id now records an unidentified,
blocking Created step. An ambiguous import failure records an uncertain Created
primary. The remaining gap is a handle that can identify that particular draft
for `draft_send`. Graph's MIME create body carries the original octets in
base64 and has no documented per-import correlation field. Message-ID can be
absent or shared by repeated imports. A recovery design needs provider-backed
correlation while preserving the caller's MIME bytes and existing Graph access.

## BUG-687 - Graph `$search` escaping is unprobed

**Reported by:** codex spar of T-rawq (source-traced; pre-existing).

`mailbox_search_url` (`crates/graph/src/account/pim/search.rs`) wraps the whole
KQL in double quotes for `$search` without escaping the quotes the generated
phrases add (`subject:"q3"` sits bare inside the wrapper), while a quote inside
a value is sent as backslash-quote and a backslash inside a value is now
doubled. Microsoft documents the backslash escape for directory objects only;
for mail it names the inner language as KQL. Nobody has checked against a live
mailbox what the wrapper consumes. A probe should send a trailing backslash, a
value holding backslash-quote, a raw phrase with quotes, and a multi-phrase
query, and compare the matches, not only whether the request is accepted. Raw
KQL holding a backslash is refused meanwhile, so a UNC path cannot be searched
raw on Graph.

## BUG-688 - A Gmail rule listed with a blank criterion cannot be recreated

**Reported by:** codex spar of T-rawq (source-traced; pre-existing shape).

`condition_from_criteria` (`crates/google/src/account/filters.rs`) maps every
present criterion to a leaf, `Some("")` and `Some(" ")` included, and
`criteria_from_condition` now refuses a blank operand, so such a listed rule is
refused on recreation. Reading a blank as absent was rejected: Gmail does not
document that an explicitly present blank equals an omitted field, and for
`negatedQuery: " "` the two readings differ (match nothing versus no
restriction), which would misreport a rule that deletes or forwards. Whether
Gmail ever returns such a criterion, and what it matches, needs a live probe;
the probe's answer decides between canonicalizing on read and keeping it as a
native-field-only value.

## BUG-642 - A Graph reply threads for its recipients but not in the sender's own conversation

**Reported by:** codex spar of T-gdraft, lateral.

Live question only; nothing hermetic is left. Structured Graph replies carry
threading as `String 0x1042` / `String 0x1039`
(`crates/graph/src/account/pim/drafts.rs`), and Graph thread queries
(`crates/graph/src/account/pim/threads.rs`) key on `conversationId`. MS-OXOMSG
derives the conversation id from the PidTagConversationIndex GUID when index
tracking applies, with a conversation-topic fallback, so whether the sent copy
lands in the parent's conversation is unknown. Check against Exchange Online:
does a structured reply's sent copy get the parent's `conversationId`, and if
not, does Graph accept and preserve a stamped conversation index through draft
create and send. `createReply` stays ruled out.

## BUG-643 - Graph inventory reads no reply threading for a draft

**Reported by:** codex spar of T-gdraft, lateral; narrowed by T-gthread.

`message_hydrate` and `thread_hydrate` now read a draft's threading from its
extended properties (one by-id GET per property, single-id filtered
`$expand`). Left: (1) the inventory lane (`inventory_entry_from_value` in
`crates/graph/src/account/inventory.rs`, used by the delta walk and the
`$batch` metadata reads in `get.rs`) still reads headers only, so a draft's
`InventoryEntry` shows no threading and disagrees with its hydration. Delta
documents `$expand`, but whether the filtered expansion is accepted, whether a
property-only write produces a delta row, and that resumed cursors keep their
old query shape are live questions. (2) Live confirmation that Graph accepts
the hydration follow-up's query shape (a refusal fails every draft reopen),
and that Graph omits the expansion only when nothing matched rather than
ever dropping it silently, since an omission reads as a clear.

## BUG-645 - A Graph series start moved via a UTC round-trip may rezone the series to UTC

**Reported by:** codex spar of T-grec (bz bifrost#11), lateral. Suspected, not
confirmed against Graph.

Graph event reads use `Prefer: outlook.timezone="UTC"`, so a consumer that edits
a recurring event's start and sends it back sends `start.timeZone: "UTC"`
(`crates/graph/src/account/calendar.rs`, `graph_time`). The range start and its
`recurrenceTimeZone` are now dated and written in the series zone, but if
Exchange expands occurrences at the wall clock of `start.timeZone`, a weekly
Oslo 00:30 meeting would sit at 23:30 UTC and drift by an hour across DST.
Rewriting the emitted start into the series zone would fix it, but changes the
start zone the consumer sent: a product decision. Needs a live check of an
occurrence after a DST boundary before a design.

## BUG-696 - A Graph range empty only by its interval phase is written

**Reported by:** codex spar of T-grecend, lateral; narrowed by T-guntil.
Needs live Graph.

`range_provably_empty` (`crates/graph/src/calendar/recurrence.rs`) refuses a
range in which no date matches the pattern with the interval and
`firstDayOfWeek` ignored. A range whose only candidate falls in a week, month
or year the interval skips (Tuesday start, every-other-week Monday-only, end
the next Monday) is still written. Graph's documentation leaves the interval
phase for an off-pattern start open: its own every-other-month first-Thursday
example from August 29 puts the first occurrence in September, which the
Exchange start-month phase model does not. A live write of such a series, read
back with its occurrences, decides which phase Graph counts from, and then
whether a phase-aware walk can refuse these too.

## BUG-760 - The Graph REST read takes a stored all-day bound's date from its UTC projection

**Reported by:** T-gallday spar (codex), lateral. Unverified against a live
server: hermetic tests cannot settle it.

`event_time` and `RecurrenceAnchor::of_stored_start`
(`crates/graph/src/calendar/recurrence.rs`) read an all-day bound fetched under
`Prefer: outlook.timezone="UTC"` by taking its date directly. If Graph projects
a Tokyo all-day Monday as Sunday 15:00 UTC, the row and a startless
replacement's anchor are a day early; the EWS reader already handles all-day
reads differently (see `reference/graph/public-folders.md` "Projection and
occurrence keys"). A live fetch of a non-UTC all-day
event under that `Prefer` decides whether the REST read needs the same
treatment. Until it is settled a patch carrying one all-day bound is refused
`Unsupported` (`graph_event_from_patch`); with the stored civil date and zone
established, such a patch could be written in the untouched bound's zone and
ordered against it.

## BUG-805 - Verify EWS FindItem threading for long public-folder References

**Reported by:** codex link of BUG-684, lateral. Suspected, unverified
against Exchange.

Microsoft's FindItem documentation limits streamable properties to the first
512 bytes (255 characters for Unicode). Public-folder inventory projects
`PidTagInternetReferences` from the FindItem response. If Exchange applies
the limit to this extended string property, the inventory chain can lose
recent ancestors or end in a partial Message-ID while GetItem carries the
full value. Verify whether this applies to the extended property and, if so,
decide how to recover complete threading without point-reading every listed
post.

[FindItem operation](https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/finditem-operation)

## BUG-1148 - Exchange import may read an information-only CalDAV line as a resource

**Reported by:** informational attendee role work (spar finding, unverified live).

CalDAV now writes an information-only recipient as
`CUTYPE=INDIVIDUAL;ROLE=NON-PARTICIPANT;RSVP=FALSE`. MS-OXCICAL's ATTENDEE
import table maps `NON-PARTICIPANT` to a resource recipient regardless of
`CUTYPE`, so an Exchange-backed CalDAV server or an Outlook import may book
the person as a resource. Check against a live Exchange-backed server.

## BUG-1196 - Graph extended-property clears use a DELETE that Graph does not document

**Reported by:** the Graph scheduled-send work (lateral). Needs live Graph.

`draft_update` (`crates/graph/src/account/pim/drafts.rs`, clearing In-Reply-To
or References) and `set_extended_property` with `None`
(`delete_extended_property` in `crates/graph/src/account/pim/messages.rs`) send
`DELETE /messages/{id}/singleValueExtendedProperties/{propertyId}`. Microsoft's
v1.0 reference for `singleValueLegacyExtendedProperty` reportedly lists only
create and get, and a shipping client (bkaankose/Wino-Mail,
`OutlookDraftUpdates.cs`) states that Graph cannot clear the deferred send
time. If Graph refuses the DELETE, the update errors after its PATCH landed. If
it answers 404 for the unsupported path, both doors can read that as already
clear (`draft_update` once a probe finds the draft, the batch path outright),
so a saved clear did not happen and the reply still threads. Check whether
Graph honours the DELETE.

## BUG-1199 - CalDAV reads a bound naming two time zones under the first one, silently

**Reported by:** the CalDAV valueless-parameter work (lateral).

A `DTSTART;TZID=Europe/Oslo;TZID=America/New_York:` line, or `TZID=A,B`,
projects on the first zone: `event_time_from_property`
(`crates/caldav/src/ical.rs`) never asks `Prop::param_conflicts`. The same
conflict on RDATE or EXDATE marks the recurrence `incomplete`. No client is
known to write it.

## BUG-1201 - A Graph directory search cursor does not pin its query

**Reported by:** the Graph directory projection work (lateral).

`DirectoryCursor` (`crates/graph/src/paging.rs`) holds the page URL, skip count
and mode, and `directory_search` (`crates/graph/src/account/contacts.rs`)
ignores `query` when resuming, so a changed query silently returns the rest of
the old search. Graph mail search and Google directory search bind it. Two
tests resume with a changed or empty query and expect the old walk
(`directory_search_resumed_header_comes_from_cursor_even_with_empty_query`,
`directory_search_only_unsupported_initial_query_falls_back_once`).

## BUG-1205 - A TLS alert at the WebSocket upgrade is reported as a network failure

**Reported by:** the net proxy work (spar finding). Not reproduced.

`connect_tunnel` (`crates/net/src/proxy.rs`) classifies errors only until
CONNECT is answered and returns the proxy's TLS stream bare. On `ws` an alert
then reaches `connect_ws_inner` (`crates/jmap/src/client_ws.rs`) as an I/O
error and becomes `Transport(Network)`; an origin demanding a client
certificate over TLS 1.3 sends its alert at just that point. It is retried as
unsent either way, but the user sees a network problem instead of a TLS one.
The origin half can use `bifrost_net::tls::TlsError::of` there; the proxy half
needs a returned stream that keeps classifying.

## BUG-1207 - An IMAP pipeline deadline discards the answers already received

**Reported by:** the shared-folder discovery bound work (lateral). Read from
code.

At its deadline `Pipeline::execute_raw`
(`crates/imap/src/connection/pipeline/mod.rs`) returns
`PipelineError::Timeout` with no per-command results, while a BYE or lost
connection keeps them. In shared-folder discovery, one stalled rights burst
loses every answer of that prefix, so a share already reported unreadable is
registered as selectable. Enforcing the deadline in the driver, as one more
failure that ends the batch, would keep completed results.
`reference/imap/connection.md` states the current contract.

## BUG-1209 - A quoted-printable vCard photo is not decoded

**Reported by:** the vCard 2.1 marker work (spar lateral) and the vCard 2.1
writer work (lateral). Read from code.

The PHOTO arm of `parse_vcard_for` and `should_replace_photo`
(`crates/carddav/src/vcard.rs`) hand the raw value to `photo_lane`, so
`PHOTO;VALUE=URL;ENCODING=QUOTED-PRINTABLE:https://example.test/p?id=3D42`, or
the bare `QUOTED-PRINTABLE`, reads as a link ending in `id=3D42`. Inline bytes
spelled the same way
(`PHOTO;ENCODING=QUOTED-PRINTABLE;TYPE=JPEG:=FF=D8...`) read as
`Unavailable`, since `inline_photo` knows base64 and `data:` only. Text fields
decode. A fix decodes at both places without unescaping TEXT twice or touching
base64. No real export with a quoted-printable photo has been seen.

## BUG-1211 - The vCard reader keeps the whitespace 2.1 allows around `;`, `=` and `:`

**Reported by:** the vCard 2.1 marker work (scout and lateral) and the vCard 2.1
writer work (lateral). Read from code.

`split_content_line` (`crates/carddav/src/vcard.rs`) does not trim parameter
names or values, so `NOTE; QUOTED-PRINTABLE:` and
`NOTE;ENCODING = QUOTED-PRINTABLE:` are not recognised as encoded and the text
shows undecoded.

The bounds of a card have the same gap. `frame` recognises `BEGIN:VCARD` and
`END:VCARD` only with no whitespace around the colon, and `bare_property_name`
keeps a trailing space, so `AGENT :` is not taken for an AGENT and
`vcard_from_patch` does not take `END : VCARD` for the end of the card:

- `END : VCARD` closing the contact's card: `vcard_from_patch` writes new
  properties after it, and `Framing::is_structural` lets an unfinished soft
  break swallow the line.
- `BEGIN : VCARD` after an `AGENT:`, or `AGENT :` itself: the assistant's card
  is never opened, so their phones and emails show as the contact's, and an
  edit of those fields replaces them.
- `END : VCARD` closing an assistant's card: the contact's later lines count as
  the assistant's and are not shown.

The spellings are from the 2.1 grammar, not from a real export.

## BUG-1224 - A vCard 2.1 line folded at a space reads with the space lost

**Reported by:** the vCard 2.1 writer work (lateral). Read from code, with the
2.1 rule taken from its specification.

2.1 unfolding keeps the leading whitespace. `logical_line_groups`
(`crates/carddav/src/vcard.rs`), the one unfolder the CardDAV reader and writer
share, drops one character whatever the version, so `NOTE:Meet me` continued as
` tomorrow` on a 2.1 card reads `Meet metomorrow`. A fix risks cards folded the
3.0 way under a 2.1 version line, by importers or by bifrost's own writer
before it wrote 2.1 forms, which would then read with an added space.

## BUG-1225 - A base64 value wrapped without indentation fails the whole card

**Reported by:** the vCard 2.1 writer work (lateral). Read from code, with the
2.1 rule taken from its specification.

2.1 ends a BASE64 value with a blank line and does not require indented payload
lines. `split_content_line` (`crates/carddav/src/vcard.rs`) rejects the first
unindented one, so the contact lands on `failed_ids`. No producer of this shape
has been seen.

## BUG-1226 - A blank line does not end an unfinished quoted-printable value

**Reported by:** the vCard 2.1 writer work (lateral). Read from code.

In `NOTE;ENCODING=QUOTED-PRINTABLE:unfinished=`, a blank line, then `TEL:123`,
`logical_line_groups` (`crates/carddav/src/vcard.rs`) passes over the blank
line and takes `TEL:123` as note text. The phone is missing, and replacing the
note deletes it. It takes a note cut off after a soft break and followed by a
blank line.

## BUG-1227 - A DAV GET body that is not UTF-8 is rewritten with replacement characters

**Reported by:** the vCard 2.1 writer work (lateral). Read from code.

`decode_body` (`crates/dav-core/src/dispatch.rs`) uses
`String::from_utf8_lossy`, so a raw Latin-1 `FN;CHARSET=ISO-8859-1:Andr\xE9`
already holds a replacement character when the splice sees it, and editing only
a phone writes the damage back into the name. It takes a server that stores raw
8-bit cards. The function is shared with CalDAV, whose reads were not traced
for this.

## BUG-1228 - CardDAV contact search may miss text stored quoted-printable

**Reported by:** the vCard 2.1 writer work (spar and lateral). Read from code;
needs a live probe.

The text legs of `query_vcard_hrefs_text` (`crates/carddav/src/client.rs`) send
a run of the query expected to appear in the stored property. On a server that
matches the stored spelling, `review=approved` is stored as `review=3Dapproved`
and a soft break can split any word, so the contact is never fetched for the
local match. Imported 2.1 cards already hold such text, and editing a 2.1 card
now writes it for any value that is not short printable ASCII, a non-ASCII name
included. Whether any server matches the encoded spelling is unverified.

## BUG-1229 - An empty `data:` photo hides a good one

**Reported by:** the vCard 2.1 writer work (spar and lateral). Read from code.

`inline_photo` (`crates/carddav/src/vcard.rs`) drops an empty payload only for
the binary form, so `PHOTO:data:image/png;base64,` after a valid PHOTO line
reads as `Present` with no bytes. A photo write with no bytes is refused, so it
takes such a line from another producer or from an older bifrost write.

## BUG-1230 - A degraded backfill re-reads the whole scope on every retry where the provider has no positions

**Reported by:** the covering-walk documentation work (scout and lateral).
Traced in source, not run.

A degraded partition makes the walk incomplete (`backfill/scope_walk.rs`), so
`engine/backfill.rs` schedules another attempt, 5s doubling to 300s, for as
long as the account is attached. IMAP and Graph report no resume positions, so
each attempt reads the scope again from the start, even when every page was
delivered and the debt's policy is still `Automatic`. An IMAP folder with one
message whose FETCH persistently omits FLAGS (`unrepresented_object` in
`crates/imap/src/account/inventory.rs`) is downloaded again and again, and IMAP
has no `repair_inventory`. The retry itself is deliberate, so that a message
which becomes readable is picked up; `reference/sync/backfill.md` states its
cost for blocked or untargeted debt, and its "without rereading hours of
history" holds only for JMAP and Gmail.

## BUG-1236 - Stalwart 0.14 saves a delegate's answer or meeting without sending it

**Reported by:** the delegate RSVP work (spar finding). Read from Stalwart
source, not run.

At v0.14.0 `CalendarEvent/set`
(`crates/jmap/src/calendar_event/set.rs` in stalwartlabs/stalwart) builds
scheduling messages from the signed-in user's addresses, on update and on
create. A delegate who answers on a manager's calendar, and is not invited
themselves, is no party to the event as the scheduler sees it: the change is
saved, no REPLY is sent, and bifrost reports success. The manager's copy says
accepted and the organizer never hears. A meeting created in the manager's name
sends no invitations. The spar partner reported that later versions use the
calendar account's addresses, which has not been checked. The set answer says
nothing, so bifrost cannot detect it after the fact. Settle whether to refuse,
if the server version can be told apart, or to record the limit beside "RSVP"
in `reference/jmap/calendar-contacts.md`, which today says only that dispatch
is the server's decision.

## BUG-1247 - A Google contact list may hide emails and phones past the hundredth

**Reported by:** the contact list edit work (spar finding). Read from the
documentation and the code.

People's `Person` schema says that for `people.connections.list` and
`otherContacts.list` the email addresses, and the phone numbers, are limited to
100. `page_from_people` and `contact_from_person`
(`crates/google/src/account/contacts.rs`) report no truncation. An update reads
the whole person, and a row missing from the submitted list is a removal, so a
form that edits a list it got from a listing and sends it back removes the
entries it never saw. It takes a contact with more than 100 emails or phones. A
fix could re-read a person whose listed count is at the limit. Whether another
read returns the rest was not checked.

## BUG-1252 - CardDAV does not read the detailed address parts of RFC 9554

**Reported by:** the contact list edit work (lateral). Read from code.

`address_from_adr` (`crates/carddav/src/vcard.rs`) reads the first seven ADR
components only. RFC 9554 section 2.1 adds room, apartment, street number and
name, building, block, district and others after the country, and tells readers
to ignore the plain street when they are there. A card that leaves the plain
street empty shows an address without a street, and one that fills both shows
the plain one. An edit of the street removes the new parts. It takes a server
or client that writes them.

## BUG-1253 - CardDAV shows alternative representations of one value as separate rows

**Reported by:** the contact list edit work (lateral) and the CardDAV job title
work (scout lateral). Read from code.

Lines that share an ALTID are one property (RFC 6350 section 5.4), but each
EMAIL, TEL, ADR, ORG or TITLE line becomes a row or half of one, so a translated
address or company shows twice, and editing one leaves the other spelling the
old value. The crate reads no ALTID. It takes a card with ALTID on one of these
properties.

## BUG-1254 - A contact can carry several primary entries, which JMAP refuses and Google sends

**Reported by:** the contact list edit work (scout and lateral). Read from code.

`mark_lowest_preference_primary` (`crates/carddav/src/vcard.rs`) marks every
EMAIL, TEL or ADR line that shares the lowest PREF, and each TYPE=PREF line is
primary too. JMAP refuses a create or update with competing primaries, so
copying such a card from CardDAV to JMAP fails. Google sends each as
`sourcePrimary` (`created` and `patch` in
`crates/google/src/account/contacts/entries.rs`), though People documents at
most one to a source. Its answer is unverified. A reader that reports one
primary is the natural fix. The writer must then keep the other lines' stored
preference. It takes a card with two equally preferred lines, or a caller that
marks two rows.

## BUG-1255 - A new `tel:` URI with parameters is escaped on CardDAV

**Reported by:** the contact list edit work (scout and lateral). Read from code.

`append_phone` (`crates/carddav/src/vcard.rs`) writes a new phone as TEXT, so
`tel:+1;ext=5` goes out as `TEL:tel:+1\;ext=5`, without `VALUE=uri`. A client
that reads the value as a URI sees the backslash. An edited line that already
has `VALUE=uri` is written right (`rewrite_text` in `vcard/entries.rs`). It
takes copying a contact with such a number to CardDAV.

## BUG-1259 - A Google linked-profile row can be copied into the contact, or make an unchanged list write

**Reported by:** the Google contact reading work (spar findings). Read from code.

Both are in `patch` (`crates/google/src/account/contacts/entries.rs`).

- An id is made from the entry's stored text. If a profile's entry changes
  between the read and the update, the untouched row's read-only id names
  nothing, `pair` never matches a read-only entry by value, and the old row is
  stored as a new entry of the contact. The user did not change it. It takes a
  profile edit in between and a form that sends that list back.
  `edit_organizations` (`crates/carddav/src/vcard/jobs.rs`) writes an
  unresolved row as new in the same way, for a `DERIVED` line that the server
  changed.
- The merged rows are compared, so a list sent without a profile's row counts
  as changed. The contact's own entries go back as they were (or an empty list),
  the update needs a writable contact and an ETag, and a request is made for no
  change. Removal of a read-only row is meant to have no effect.

## BUG-1260 - A Google directory card takes the first organization, whichever that is

**Reported by:** the Google contact reading work (scout lateral). Read from code.

`person_to_directory_card` (`crates/google/src/account/contacts.rs`) takes
company, title and department from `organizations[0]` of the merged person, with
no regard to `primary` or `current`, and People promises no order
(`contacts/entries.rs` and `contacts/name.rs` both rely on that). A directory
result can show a former or secondary job. Phones keep People's order too. It
takes a directory profile with several organizations.

## BUG-1266 - CardDAV refuses an update that sends back a stored value it could not write

**Reported by:** the CardDAV unchanged-fields work (spar finding). Read from
code.

`check_patch` (`crates/carddav/src/vcard.rs`) encodes every field of the patch
before the card is fetched, so a control character in a stored value, such as a
quoted-printable `=01` in a NOTE, TITLE or EMAIL, refuses the whole save, also
when the user edited another field and the value would have been left alone.
`contact_update` promises refusal before any I/O and only the fetch shows that
the value is unchanged, so the two have to be weighed. It takes an old card with
such a character and a form that sends every field.

## BUG-1268 - CalDAV reads the dates of a restated schedule on the stored clock, not on the clock of the start sent with it

**Reported by:** the CalDAV unchanged-fields work (spar finding). Read from code.

The shared contract puts recurrence keys on the clock of the start in the same
patch (`reference/types/calendar.md`), and JMAP documents its one exception.
When the sent start names the stored instant on another clock, `patch_to_ical`
(`crates/caldav/src/ical.rs`) keeps the DTSTART line and anchors the recurrence
lines it writes on the stored start, so the keys are read there. Store
`DTSTART:20260601T090000Z`, `RRULE:FREQ=DAILY`, `EXDATE:20260602T090000Z`, and
patch the start `2026-06-01T10:00:00+01:00` with a `Set` whose exdate is
`2026-06-02T09:00:00` (08:00Z on +01:00): 09:00Z is written. An exdate of
`10:00`, meaning the stored 09:00Z, is written as 10:00Z.
`reference/caldav/icalendar.md` says the keys of an echoed schedule are on the
clock of the start sent with it, and says nothing of the write. A test keeps the
rule on the stored clock for a legacy `+01:00` start echoed in UTC, so the rule
and the dates have to be ruled apart. A consumer that respells only the start
and leaves the keys as read gets the right dates today. It takes a whole
schedule sent with a start whose offset differs from the stored one.

## BUG-1269 - A CalDAV update never raises `SEQUENCE` or stamps the change

**Reported by:** the CalDAV unchanged-fields work (scout lateral). Read from
code.

`patch_to_ical` (`crates/caldav/src/ical.rs`) leaves `SEQUENCE`, `DTSTAMP` and
`LAST-MODIFIED` as stored, also when the organizer moves a meeting. RFC 5545
section 3.8.7.4 has the organizer raise `SEQUENCE` on a significant change, and
scheduling uses it with `DTSTAMP` to tell a new revision from an old one. An
Outlook user expects a moved meeting to reach the attendees as a new version.
What scheduling servers and attendee clients make of an unraised number was not
checked.

## BUG-1270 - CalDAV shows an event with an unrecognized `CLASS` as not restricted

**Reported by:** the CalDAV unchanged-fields work (spar finding). Read from code.

`event_visibility` (`crates/caldav/src/ical.rs`) maps a `CLASS` it does not know
to `Default`. RFC 5545 section 3.8.1.3 has a reader treat such a value as
`PRIVATE`. An Outlook user sees an ordinary event where another client marked it
restricted. The stored line survives a save that sends `Default` back. What
other clients write there was not looked at.

## BUG-1271 - A strong DAV entity tag that begins with `W/` turns weak

**Reported by:** the CalDAV unchanged-fields work (spar finding). Read from code.

`EntityTag::normalized` (`crates/types/src/etag.rs`) strips the quotes of a
strong tag, so `"W/abc"` is stored as `W/abc` (`response_etag`,
`crates/dav-core/src/etag.rs`) and is parsed as weak from then on. A guarded
update that writes nothing is refused `Unsupported`, and an unguarded write
sends `If-Match: *`. It takes a server whose strong tags begin with `W/`; none
is known.

## BUG-1272 - A redirected DAV GET pairs its entity tag with the requested URL

**Reported by:** the CalDAV unchanged-fields work (spar finding). Read from code.

`DavCollectionClient::get` (`crates/dav-core/src/collection.rs`) reports the
requested URL after a redirect, where `get_current` beside it reports the URL
that answered, since a tag belongs to that resource. The CalDAV update reads
through `get` and writes to the requested URL under that tag. A redirected PUT
follows too, so harm takes a server that redirects the GET of an item and not
its PUT; none is known.

## BUG-1286 - A blank part of a structured name shows as extra spaces

**Reported by:** the blank CardDAV name work (scout and spar finding). Read from
code.

`join` (`crates/types/src/contact/name.rs`), behind `compose` for CardDAV, JMAP
and Google, skips empty parts but not parts of only spaces. `N:Doe;Jane; ;;`
without an FN shows "Jane", three spaces, "Doe", and the CardDAV contact search
compares literally, so "Jane Doe" does not find the contact by name. The rename
rule uses the same join, so the fix belongs there. It takes a server or client
that writes such a part and no display name.

## BUG-1287 - CardDAV shows text fields of only spaces, and a blank note hides a real one

**Reported by:** the blank CardDAV name work (scout and lateral). Read from code.

NOTE, EMAIL, TEL, TITLE, ORG and the ADR parts are tested for empty only
(`crates/carddav/src/vcard.rs`, `vcard/entries.rs`, `vcard/jobs.rs`,
`vcard/note.rs`), while a name of only spaces counts as none. A blank NOTE after
a real one is the note shown, and a blank email or phone is an empty row. An
edit touches the shown note alone, so the hidden one is not lost. It takes a
server or client that writes such a line.

## BUG-1288 - Graph writes a contact name of only spaces instead of clearing it

**Reported by:** the blank CardDAV name work (scout lateral). Read from code.

`ContactPatch::display_name` promises that a blank name clears the name, and
CardDAV, JMAP and Google do that. `graph_contact_from_patch` and the create
builder (`crates/graph/src/account/contacts.rs`) send the spaces as given, and
the reader shows them back; the EWS public folder reader filters them. What
Exchange makes of such a name was not checked. It takes a form that sends one.

## BUG-1291 - The implicit move to Sent can undo a cancel that came first

**Reported by:** the JMAP held and declined sends work (spar finding). Read from
RFC 8621 section 7.5, not seen.

The server runs `onSuccessUpdateEmail` as a separate, unguarded `Email/set`
after the submission. If another client lists, cancels and gets the message back
in Drafts between the two, the move then files the message in Sent. It was never
sent, and the cancel had reported `Restored`. A restamped copy keeps `$draft`
and stays editable, but the user no longer finds it in Drafts. A message sent as
stored loses `$draft` too and looks sent. The send door reads the implicit
answer but not whether its submission was cancelled meanwhile. It takes a server
that lets another client's requests in between the two steps, and a whole cancel
within that moment.

## BUG-1296 - Abandoning a held JMAP message whose send left no trace lets a queued replay send its draft

**Reported by:** the work on JMAP sends the server no longer lists (spar
finding). Narrowed by the fix that retires the draft of an accepted send.

`abandon` (`crates/jmap/src/sync/pim/schedule_claim.rs`) retires the draft
behind a held message when the accepted marker, a carrier, a claim or a listed
cancellation proves that the server accepted the send. With none of them, an
import that was never submitted cannot be told from an accepted send, so the
draft stays, and the outbox of a device that lost the answer can still send it.
It takes a lost answer, a server that has dropped the submission, and a second
device used before the first one is back.

## BUG-1303 - A request can carry a caller's Authorization header and the account bearer

**Reported by:** the Authorization framing work (spar finding). Read from code.

`RequestBuilder::header` (`crates/net/src/request.rs`) appends, and
`build_request` appends the account bearer after it. A caller that sets an
`authorization` header on an account with a token source, and does not call
`without_bearer_auth`, sends both. A 401 then refreshes the account token, and a
second one is `AuthLost`, although the server may have judged the other header.
`RequestBuilder::authorization` replaces and turns the bearer off, so only the
string setter is open to it. No caller in this workspace does it, as JMAP Basic
and DAV both turn the account bearer off. It takes a consumer of the public
builder.

## BUG-1304 - The JMAP WebSocket upgrade forgets a 401 it already got

**Reported by:** the Authorization framing work (lateral). Read from code.

`connect_ws` (`crates/jmap/src/client_ws.rs`) refreshes the bearer token after a
401 and tries again. If the refresh fails, the new token cannot be framed, or
the second upgrade times out or loses its connection, the error says only that,
with no `Attempt` cause for the answered upgrade. The HTTP loop keeps it in
`AttemptHistory`. The consequence is thinner support evidence; the upgrade is a
GET, so nothing can be committed twice.

## BUG-1305 - An OAuth token that cannot be framed fails an IMAP bulk change once per folder

**Reported by:** the unusable login work (lateral). Read from code.

The SASL layer refuses such a token as `Request(Malformed)`
(`InvalidOAuthField`, mapped in `crates/imap/src/connection/dispatch/auth.rs`).
`stream_terminating` (`crates/imap/src/account/mutate.rs`) does not count that
kind, so `flush_mutation_groups` goes on to the next folder, which asks for a
connection and fails the same way. Every target gets an outcome, but the stream
does not end as it does for a login that cannot be used. It takes a token source
that starts to return such a token, and a bulk change over several folders with
no usable connection left in the pool.

## BUG-1314 - A Graph bulk write answer can give one message another's validator

**Reported by:** the Graph draft handle work (spar finding). Read from code.

`update_etag_cache_from_responses` (`crates/graph/src/account/mutate.rs`) takes
the validator from the body of a `$batch` write answer without comparing the
body's `id` with the message of that leg. By-id reads and batch hydration refuse
such a body. The next flag change of that message then sends a wrong `If-Match`
and gets a 412. It takes a server that answers a leg with the wrong message.

## BUG-1316 - A multipart boundary found only on the closing line loses the content silently

**Reported by:** the MIME damage warning work (spar finding). Read from code.

With `boundary=b`, parts between `--a` lines and then `--b--`, `split_multipart`
(`crates/mime/src/parse.rs`) finds a closed multipart without parts. Nothing is
listed and nothing is marked. Without the `--b--` line the bytes are kept as a
file. A legal empty multipart with a notice for old readers in its preamble
looks alike, so a fix has to settle what to do with that. It takes a sender or a
gateway that rewrites the boundary in some places only.

## BUG-1319 - An empty file with contradictory transfer labels is reported as lost

**Reported by:** the MIME damage warning work (lateral). Read from code.

`transfer_outcome` (`crates/mime/src/parse.rs`) answers `Lost` for any part with
no decoded bytes and conflicting or folded transfer labels, although an empty
body is empty under every encoding. The damage warning on such a file
(`in_doubt`, `crates/mime/src/select.rs`) is a false alarm for the same reason.
It takes an empty attachment with contradictory labels.

## BUG-1320 - Gmail `get_draft` does not check which draft was answered

**Reported by:** the Gmail draft save work (scout lateral). Read from code.

`get_draft` (`crates/google/src/gmail/api.rs`) returns whatever draft the answer
holds, where `get_message` and `get_thread` refuse another id as a contract
violation. `draft_update` writes what it read into the requested id, and
`draft_send` builds its submission from it. It takes a server that answers with
the wrong draft.

## BUG-1321 - A Gmail draft save that landed can be reported as failed

**Reported by:** the Gmail draft save work (lateral). Read from code.

`update_draft` (`crates/google/src/gmail/api.rs`) decodes the answer of the PUT
as `GmailDraft`, which needs an `id` and a `message`, and `draft_update` then
discards it. A 200 without one of them is `Protocol(ParseFailed)`. The create
door reads the same kind of answer as `CreateAnswer`, so that a save that worked
is reported as saved (`reference/google/mail.md`, "Acknowledged creates without
an id"). It takes a successful answer without the draft's message.

## BUG-1322 - An attachment search by name does not find the name the user sees

**Reported by:** the attachment file name work (scout and lateral). Read from
code.

Hydrated names have path separators and control characters removed
(`attachment_file_name` in bifrost-types), but `attachments_match`
(`crates/imap/src/account/parts.rs`, names from `filename_of`) and `part_names`
(`crates/jmap/src/sync/pim/search_verify.rs`) compare the stated name. A file
called `a/b.pdf` shows as `ab.pdf`, and a search for `ab.pdf` does not find it.
`reference/types/mail.md` states that search compares with the name in the
message, without a reason. It takes a sender who puts a separator or a control
character in a name.

## BUG-1325 - Graph `draft_send` and `draft_update` by a native handle do not see a queued send

**Reported by:** the Graph draft discard work (spar finding). Read from code;
needs a live probe.

`open_draft` (`crates/graph/src/account/pim/drafts.rs`) checks the message state
only for a lookup handle. A caller that still holds the handle after scheduling
can send `/send` a second time, and whether Exchange refuses, ignores or
duplicates that is not known here. The PATCH of an update is reported to be
refused, but an update that only clears a threading value sends property DELETEs
with no PATCH, and nothing is reported about those. The comment at `open_draft`
says that neither door can take a queued message away, which does not answer
either case. A check would cost up to three reads per call.

## BUG-1328 - A reply cannot tell an absent Reply-To from one that cannot be read

**Reported by:** the IMAP preview and recipients work (spar finding). Read from
code; all providers.

Both are an empty `Message::reply_to`, and `Message::incomplete` does not say
which field lost something. A client that falls back to From can then answer
somebody the sender did not want to have the reply. It takes `Reply-To: payroll`
in a mail from somebody else.

## BUG-1330 - The bulk IMAP `Headers` read asks for an item that IMAP4rev2 removed

**Reported by:** the IMAP preview and recipients work (lateral). Read from code.

`Projection::Headers` on `get_stream` fetches `RFC822.HEADER`
(`FetchSelection::attributes`, `crates/imap/src/account/hydration.rs`). RFC 9051
removed that item, so a server that speaks IMAP4rev2 only can answer BAD.
`BODY.PEEK[HEADER]` exists in both revisions. No such server has been tried.

## BUG-1333 - Gmail's `snippet` may reach the preview with HTML escapes

**Reported by:** the IMAP preview and recipients work (scout and lateral).
Unverified against a live server.

`message_from_gmail` (`crates/google/src/account/pim/hydrate.rs`) puts `snippet`
into `body_text` as it is. Gmail is reported to escape HTML characters in it
(`&#39;`), which the user would see. Nothing in the repository establishes that,
so check a live answer first.

## BUG-1334 - IMAP `draft_send` can report a live draft as gone

**Reported by:** the draft discard and lookup work (scout and lateral). Read
from code.

`fetch_draft` (`crates/imap/src/account/compose/mod.rs`) keeps the rows that
name the draft's UID and answers `NotFound(Message)` when there is none, also
beside a row without a UID, which may be the draft's own. Hydration, raw reads
and the read before a write treat that as unknown
(`RequestedRows::unattributed`). It takes a server that leaves the mandatory UID
out of a FETCH row.

## BUG-1335 - The Graph draft lookup never follows a next link

**Reported by:** the draft discard and lookup work (lateral). Read from code;
needs a live probe.

`find_send_draft` (`crates/graph/src/account/pim/send.rs`) takes a page with a
next link, holding one message or none, for `Protocol(ContractViolation)`. Graph
paging allows short and empty pages, so such a draft could never be found by its
lookup handle. Whether Exchange pages this filtered query like that is not
known. It takes a send whose create lost its answer.

## BUG-1336 - A copy of a Graph draft may make its lookup handle ambiguous for good

**Reported by:** the draft discard and lookup work (lateral). Read from code;
needs a live probe.

`find_send_draft` (`crates/graph/src/account/pim/send.rs`) treats two messages
with one draft token as a broken contract. If Outlook copies the extended
properties when a user copies a draft, the token goes with them: Graph broke
nothing, and neither copy can be sent, edited or discarded by the handle. That
Outlook copies the property is not checked. It takes a send whose create lost
its answer and a copy of its draft.

## BUG-1337 - A Gmail draft error does not name the draft

**Reported by:** the draft discard and lookup work (scout and lateral). Read
from code.

`GmailErrorContext::draft` (`crates/google/src/account/error.rs`) sets the
resource and no scope, where message and thread errors have theirs, so a failed
draft update, send or discard does not say which draft. `ErrorScope` has no
draft scope; Graph and IMAP use the message scope with the handle.

## BUG-1338 - A Gmail draft edit can act on a body form the user was never shown

**Reported by:** the lost text version work (spar finding). Read from code.

Hydration (`selected_body`, `crates/google/src/account/pim/hydrate.rs`) reads
Gmail's parsed parts, and a draft edit (`edit_content`,
`crates/google/src/account/pim/draft_edit.rs`) reads the raw message. If the
text of one form sits behind an attachment id and its fetch fails for good (a 404
or malformed data), the user is shown the other form alone, marked incomplete,
while the raw message still has both. With healthy plain text and HTML whose HTML
could not be fetched, a patch that clears only the plain text leaves the HTML the
user never saw as the whole body, and a patch that clears the HTML deletes text
the user never saw. It takes a draft with text long enough for an attachment id,
a fetch that a retry does not fix, and a patch that clears exactly one form.

## BUG-1339 - The preview of a public-folder message is always empty

**Reported by:** the preview and recipients work (scout and lateral). Read from
code.

`message_from_ews_item` (`crates/graph/src/account/pim/hydrate.rs`) takes the
text of `HydrationProjection::Preview` from `EwsItem::body_preview`.
`parse_get_item_response` (`crates/graph/src/ews/parse.rs`) always sets that to
`None`, and `get_item_body` (`crates/graph/src/ews/ops.rs`) does not request
`item:Preview`; only the `FindItem` listing does. So `body_text` is `None` for
every public item, where `reference/graph/public-folders.md` "Hydration" promises
`BodyPreview`. The tests of the projection set the field by hand, which hides
this. It takes any `Preview` read of a public-folder message.

## BUG-1340 - A public-folder message never shows its Reply-To or Bcc

**Reported by:** the preview and recipients work (scout and lateral, and the spar
partner). Read from code.

`get_item_body` (`crates/graph/src/ews/ops.rs`) asks for To and Cc only, and
`message_from_ews_item` fills `reply_to` and `bcc` with empty lists while
`Message::incomplete` stays false. A reply then goes to the sender although the
sender asked for another address. It takes a public-folder message with a
Reply-To. Whether Exchange returns Bcc for a public item is not checked.
