# Calendar and contacts

This page covers the two PIM surfaces beside Gmail: People contacts and the
directory, and Google Calendar reads and writes. Both share the account's
transport and shutdown adapter ([account.md](account.md)), the
[acknowledged-create rule](mail.md#acknowledged-creates-without-an-id), and
the [page cursor envelope](account.md#caller-owned-page-cursors). Their
partial-commit records follow the shared contract in
[error-model.md](../error-model.md).

## Contacts

People contacts use `people/me/connections`, `people:get`,
`people:createContact`, `people:updateContact` and `people:deleteContact`.

### Books, groups and corpora

The account exposes three kinds of book:

| Book | Source | Corpus |
|---|---|---|
| `google:contacts` (synthetic) | `people/me/connections` | `ContactCorpus::Main` |
| `contactGroups/*` | `contactGroups.list` | `Main` |
| `google:other-contacts` (synthetic, read-only) | `/v1/otherContacts`, read mask names, emails, phones, metadata | `ContactCorpus::OtherAutoCollected` |

The corpus lets a consumer route the two corpora to separate stores without
matching on the provider. `contact_get` derives it from the resource name
(`otherContacts/*` is auto-collected). List and search accept no id,
`google:contacts` or a group id. A group-scoped query filters returned
contacts by `contactGroupMembership`, and a group-scoped create adds that
membership. `address_books_list` walks `contactGroups.list` with the
10,000-page budget ([errors.md](errors.md#page-refusals)) and returns `Err` on
refusal, never the accumulated prefix.

Groups are labels, not locations: every card reports its corpus book, never a
group. An update's `address_book_id` is accepted only as an echo of that book
and is `Unsupported(ContactUpdate)` before I/O for any other target, groups
included. Adding a membership would be a copy the card never shows as a move,
and the only membership to drop is `myContacts`, which hides the contact; an
enterprise user moving a contact expects it moved or a clear refusal. A
versioned patch of a book echo alone is refused, since no write would enforce the
version.

### Contact fields

Create and update send email, phone and postal address labels verbatim in the
writable People `type` field, so a custom label survives a save. Readers fall
back to the output-only `formattedType` when People returns the literal
`custom` type with a nonempty label. Preferred values are written as
`metadata.sourcePrimary`; readers use the merged `metadata.primary`.

`updateContact` replaces a whole array, so `account/contacts/entries.rs` sends
back each entry with the members the shared row doesn't show, such as an
email's `displayName` or a job's dates. The shared rule decides
which entry a row edits
([types/contact.md "Editing a list"](../types/contact.md#editing-a-list)). An
unchanged list leaves both the body and `updatePersonFields`. In addition:

- **Profile entries** (a `metadata.source` that isn't `CONTACT`) are read-only
  and never sent, since People documents that it doesn't modify non-contact
  data. Removing one leaves it.
- **The contact's own preference** can be hidden behind a profile's. It stays
  until the user picks another entry, and then only that one has it.
- **A renamed organization** loses `phoneticName`, `symbol` and `domain`.
- **A department** is the one unit of an organization. A department or
  title alone shows an empty `company`. Clearing one leaves the others, and an
  empty unit counts as cleared.
  See [Companies and units](../types/contact.md#companies-and-units) for the
  refusal when a copy would lose a unit.
- **An address** shows `poBox`, `extendedAddress` and `streetAddress` in that
  order as `street`, as CardDAV does, without empty lines. An edited address keeps each line in its
  member, and a line of no known member goes into `streetAddress`. If the lines
  no longer follow that order they all go there, as on a new address.
  `countryCode` goes with the country.
- **An emptied row**, a job without company, units or title, or an address
  without street, parts and text, is removed with what it didn't show. You have
  no row left to remove that with. The old `formatted` text sent back beside
  emptied parts doesn't keep the address. A stored entry that would show such a
  row, such as dates alone, isn't shown and stays.

`account/contacts/note.rs` reads and writes `notes` as the contact's own
biography (a `CONTACT` source, or no source):

- **The note id** names the biography slot by resource name and records the
  text shown. A note sent back as shown is left alone, even if it was rewritten
  since. So read the contact again after a save: text changed back under the old
  id counts as unchanged. A clear of a note that was rewritten since is
  `ConcurrencyConflict`, so it never deletes the newer text. The id matches the name the caller used or the one
  People answers with, since a contact can be renamed. Auto-collected contacts
  are read-only. See
  [Editing the shown note](../types/contact.md#editing-the-shown-note).
- **A profile's biography** is not shown. It is what the person says about
  themselves, and a user who clears their note expects an empty box, not that
  text.
- **An unchanged note**, or an empty one where there is none, leaves both the
  body and `updatePersonFields`. An empty note clears.
- **An HTML note** (`contentType` `TEXT_HTML`) is shown with its tags. A changed
  one stays HTML while it still has tags and every one was in the old text, so
  correcting a word keeps the formatting. Any other new text is `TEXT_PLAIN`, so
  a newly pasted `<ada@example.test>` stays visible. This is best effort: a note that
  stays HTML reads the new words as HTML too. What People does with a resent
  `contentType` is unverified.

People merges the names of every source into one array without a promised
order, so `account/contacts/name.rs` picks one for reads and writes alike. A
card shows the contact's own name (a `CONTACT` source, or no source), since a
user who saved a colleague under a name of their own expects to keep seeing
it, and else the primary one. Two `CONTACT` names are settled by the primary
flag, then the source id. A directory card shows the primary name.

`displayName` is output only, so a name is written as its parts:

- **Create** writes the whole name into `givenName`, where People puts a name
  without a family name. A display name is never split into guessed parts. A
  blank name writes none.
- **Rename** follows the shared rule
  ([types/contact.md "Renaming a contact"](../types/contact.md#renaming-a-contact)),
  and an undivided name goes into `givenName` alone. A changed part loses its
  phonetic twin and `phoneticFullName`. Exactly one name is written, without
  the composed, free-form and metadata members, because People refuses more
  than one for a contact and leaves a profile's names alone. An update of
  other fields sends none of the names read.
- **An unchanged name** leaves both the body and `updatePersonFields`. If
  nothing else is to be written no PATCH is sent, and the GET answers a caller
  version: a different source ETag is `ConcurrencyConflict`.
- **A profile name** shown on a contact without a name of its own is not
  copied, edited or cleared. A new name becomes the contact's own, undivided.

"Lovelace, Ada" for a contact stored as Ada Lovelace keeps the parts, and
People goes on showing its own spelling. Which parts People shows, and how, is
unverified against live Google.

Photos are bytes; the shared `photo_url` is read-only:

- On read, `photo_url` skips People's `default` photos (the generated letter
  avatar; an absent `default` is false) and prefers the provided photo marked
  `metadata.primary`, else the first, so a card reports a photo only when the
  contact has one. Bytes are never fetched: `photo` is
  `ContactPhotoState::NotRead`.
- A URL set or clear, and a create carrying `ContactCreate.photo_url`, are
  `Unsupported` before I/O, since `updateContactPhoto` needs bytes. The create
  is refused rather than made without the photo the user set. Both refusals
  carry `UnsupportedReason::DataRepresentation` and a `PhotoUrl` /
  `Unwritable` field violation, so a copy flow can drop the URL instead of
  reading "this book takes no creates".
- `ContactPatch.photo` calls `updateContactPhoto` (field mask in the body), and
  clearing it calls `deleteContactPhoto`.

`contact_create` reads the answer's `resourceName` under the acknowledged-create
rule. `contact_create_preflight` runs the create's pre-I/O preparation
(`prepare_create`: book check, `photo_url` refusal, Person mapping) and sends
nothing.

### Updating contacts

Update fetches the raw `Person`, keeps its CONTACT source identity, and
replaces only fields the `ContactPatch` names. `contact_update` returns
`ContactUpdated` with the contact's id afterwards: People can change
`resourceName` when an edit links a contact to a profile (a verified email or
phone), so the `updateContact` answer's name is the reported id and the target
of a following photo leg. The update decodes only that identity. A photo-only
update returns the input id; book moves are refused, so nothing else changes
it.

The fields leg and photo leg are a multi-step write:

| Situation | Result |
|---|---|
| Fields answer has an absent, empty or non-string name | `UpdatedWithoutIdentity` with a `Protocol(MissingField)` leaf; a pending photo is not sent to a guessed name, and the error records the committed fields leg as `Blocking` with incomplete targets |
| Photo leg fails after fields were acknowledged | Committed Repeatable `Updated` contact effect, photo request as its own `Updated` primary; application from the photo leaf, original kind, scope, transmission, recovery and timing kept |
| Photo fails after a fields leg that renamed the contact | The fields leg is recorded `Blocking` against the new name |

An Outlook user expects acknowledgement that fields were saved even when the
response can't identify the contact. Replay refetches source metadata and
converges on the requested values: a stored rename reads as unchanged, or as
another spelling of the same parts.
The name is judged against the person the replay reads, so an edit that also
unlinked a profile can store the profile's name on replay.

### Contact versions

`ContactCard.version` is the CONTACT source's `metadata.sources.etag`, never
the merged `Person.etag`. People `updateContact` requires source metadata and
rejects a stale source ETag with 400 `failedPrecondition`
([Person](https://developers.google.com/people/api/rest/v1/people#Person),
[Source](https://developers.google.com/people/api/rest/v1/people#Source),
[updateContact](https://developers.google.com/people/api/rest/v1/people/updateContact)):

| Update | ETag sent |
|---|---|
| Versioned | The caller's `expected_version` in the source; requires exactly one CONTACT source with an ETag, else fails locally |
| Unversioned, one source ETag | That ETag in the source, merged `Person.etag` omitted |
| Unversioned, missing or ambiguous source ETags | The merged `Person.etag`, source metadata unchanged, since the API doesn't say which source a write targets |

`ContactCard.version` is absent for ambiguous or missing source tokens and for
OTHER_CONTACT. Versioned empty patches, a book echo alone included, and versioned patches with a photo
action are refused before I/O (a `Photo` / `ExclusiveWith(ExpectedVersion)`
violation), because the photo calls can't enforce the token. There is no
refresh-and-retry of a rejected token. People tokens are opaque JSON values:
nonempty tokens are forwarded verbatim, and empty or non-ETag versions are
`Unsupported` (see [Entity tags](#entity-tags)).

`contact_delete_if_version` refuses supplied versions before I/O, and
conditional delete is not advertised: `deleteContact` has no ETag
precondition, and a local GET-and-compare can't enforce one across the
deletion race
([deleteContact](https://developers.google.com/people/api/rest/v1/people/deleteContact)).

### Contact search and directory

Contact search sends the People empty-query warmup before `searchContacts` so
the cache is populated after mutations. A transient warmup failure is ignored,
since it only primes the cache; a terminal one propagates.

`directory_search` searches the organization directory, separate from the
personal corpus, and returns `Page<DirectoryCard>`; `directory_search` and
`directory_enumerate` are both advertised. An empty query enumerates through
`people:listDirectoryPeople` with no warmup; a nonempty query runs
`people:searchDirectoryPeople` after a warmup. Both use
`sources=DIRECTORY_SOURCE_TYPE_DOMAIN_PROFILE` and a
`names,emailAddresses,phoneNumbers,organizations` read mask. Rows without email
are dropped; the first email is the key and the rest fill `additional_emails`.
Pages default to `truncated: false`, with continuation in `next_cursor`.

Authorization failures, including a missing directory scope, propagate on the
warmup and every page. A 403 can't distinguish an absent directory from
withdrawn access, and enterprise users expect an actionable refusal rather than
an apparently empty organization. Transient warmup failures fall through to
the query.

### Contact and directory cursors

Personal and other-contact lists, contact and other-contact search,
autocomplete and directory search each request one provider page and return
its token, so they resume at page boundaries and never clip a page. Each binds
its walk criteria as a JSON array:

| Surface | Criteria |
|---|---|
| Contact list | `["connections", group or null]`, or `["otherContacts"]`, so neither endpoint gets the other's token; no book and `google:contacts` share a walk |
| Contact search | `[query, group or null]`; the book is validated first, so an unsupported id is never read as "no group" |
| Directory search | `[query, pageSize]`, the exact wire size |

The group filter runs after Google's page, so a cursor carried to another group
would skip that group's members on pages already walked. Page size is not
bound except for directory search: Google requires a continuation to repeat
every parameter of the call that issued its token, so a changed size restarts
rather than failing mid-scroll. The size is the caller's limit capped at the
endpoint maximum (1000 list, 500 search), so limits capping to the same size
share a walk. A zero-limit directory continuation is judged by its query and a
size a real request could have sent.

## Calendar

Google Calendar maps lifecycle status, availability, visibility, attendees
and recurrence on read, create and update. Organizer is server-derived: a
create carrying a shared organizer is `Unsupported` rather than dropped.

### Event ids

Event ids keep the `calendar::event` spelling, so a stored event keeps its id;
the typed JSON key is minted only when a component contains `::`, which Google
calendar addresses and base32hex event ids never do. Readers accept both.
Calendar ids are path components on event URLs and the `events.move`
destination is a query value, each through its encoder. The path encoder
double-escapes the complete `.` and `..` components, so a provider id can't
resolve as path navigation.

### Calendar list and search

`calendars_list` walks every `calendarList` page at 250 items with the
10,000-page budget ([errors.md](errors.md#page-refusals)), checking the next
token before following it, even on the last budgeted page. It returns a
`Vec<Calendar>` rather than a `Page`: the walk is bounded, a real account is
one page, and the trait keeps `Page` for corpora large by nature. Each page
costs one request unit.

Event search sends `showDeleted=true` only when
`EventSearchRequest::include_cancelled` is set (default `false`, where Google
hides cancelled events); the stubs that returns use the tombstone projection
below. Each calendar's hits are requested in start order, under the same
`singleEvents=true` rule as [range reads](#range-reads); that ordering beside
free text and `showDeleted=true` is unverified against live Google.

The search cursor binds `[calendar id or null, query, include_cancelled]`.
Null is the cross-calendar walk, so a single-calendar token is never parsed as a position
and a position is never sent as a `pageToken`. The literal calendar id is
bound: `primary` and its concrete id are separate walks. Page size is not
bound. A single-calendar search requests one provider page.

Cross-calendar search runs `calendars_list`, then walks calendars primary
first and the rest by id, until the result limit or a page boundary. Google's
list order isn't stable between calls; ids and the primary flag are. A
calendar added mid-walk that sorts before the position is not visited. The
position, carried as the envelope's token, names a calendar and one of three
states:

- **Enter afresh.**
- **Follow** Google's next token at the `maxResults` of the request that issued
  it, since Google requires a continuation to repeat its request.
- **Replay** a page the previous call stopped inside, at its recorded size,
  skipping the raw rows consumed and checking they still fingerprint the same:
  FNV-1a over event ids, the row's serialization for an id-less row, and
  whether each row projected, so a row once in `failed_ids` that now projects
  is a changed page.

An empty next token ends the calendar. A page longer than the room left,
including an over-delivered one, is resumed inside rather than clipped. A
refused row is consumed in wire order, reported once and not counted toward
the limit; per-calendar `failed_ids` are concatenated into the result. The
position is parsed before calendars are listed; only resolving its calendar
waits for the list. The per-calendar fetch returns Google's raw token, and
only the account boundary mints a cursor.

| Failure | Classification |
|---|---|
| Position names a calendar no longer listed | `ConcurrencyConflict`, `AttemptCause(Unsent)`, retry after a state refresh |
| Replayed prefix changed | `ConcurrencyConflict`, `AttemptCause(Acknowledged)`; restart the search |
| Token handed back unchanged | Repeated-token page refusal |
| Older position layouts | `invalid_page_cursor`: none recorded the issuing size or a list-order-independent place |

### Range reads

`events_in_range` reads the window on the viewer's clock (`EventRange::window`,
[types/calendar.md](../types/calendar.md#event-ranges)). A missing or malformed bound, or a zone nobody
resolves, is `Request(Malformed)` before any request. Google selects an
all-day event by the calendar's midnights, not the viewer's, so a June 2
birthday on a calendar fourteen hours ahead can end before the viewer's June 2
begins. The query therefore covers the viewer's timed window and the viewer's
dates read at every midnight from UTC+14 to UTC-12, whole seconds rounded
outward, with `timeMin` a second below the start because Google compares ends
strictly. `RangeWindow::admits` prunes what the widening let in: timed rows by
instant, all-day rows by date label. A cancelled row is never pruned, since it
is deletion evidence, and a page pruned empty keeps its continuation.

The read sends `showDeleted=true` with `singleEvents=true`, so cancelled
recurring instances stay visible as `EventStatus::Cancelled`. It also sends
`orderBy=startTime`, so a consumer painting an agenda page by page fills it
from the start. Google refuses that ordering with a 400 unless
`singleEvents=true` is sent; `showDeleted=true` doesn't affect it. Whether an
ordered read includes every cancelled row that carries no `start`, and where
it places them, is unverified against live Google. Each call requests one
provider page.

The range cursor binds the calendar id, the planned window's instants and
civil dates, the viewer's zone, and the emitted selection and ordering
parameters including `timeMin` and `timeMax`; the local overlap guard can
change while the widened bounds stay the same. A changed walk or an unbound
range cursor is `invalid_page_cursor` before any request, so a user switching
weeks or zones reloads without skipped events. Equivalent bounds that plan the
same window continue it, and page size can change between pages.

A zero limit is `Request(Malformed)` here rather than an empty page: a
successful empty final page is coverage evidence a consumer may clear cached
appointments on, and an Outlook user keeps seeing meetings until the calendar
was actually checked.

### Event projection

Status maps through Google `status`; an absent status is `Confirmed`, Google's
default, so `Unknown` means only an unrecognized value. Projection failures
are per item: `page_from_events` puts a refused event on `Page::failed_ids`
under its composite id and serves the rest, as bifrost-jmap and bifrost-caldav
do.

Times project by shape:

| Event | `start` | `end` |
|---|---|---|
| Cancelled instance with only `originalStartTime` | `originalStartTime` | `originalStartTime` |
| Cancelled standalone stub (id and status only) | Empty-valued | `None` |
| Cancelled, start without end | Start | `None` |
| Live, `endTimeUnspecified: true` | Start | `None`; the provided end is a placeholder, and a missing one is not refused |
| Live without start, or start without end | Refused `Protocol(MissingField)` | |

A deletion notice is not a malformed event, and it is what `showDeleted=true`
asked for. A live event missing its end is refused because Google documents
that an end is provided even when unspecified, so a zero-length projection
would invent a duration. The shared typed start owns `is_all_day()`, including
a cancelled instance whose start comes from `originalStartTime.date`, so no
separate flag can contradict the date.

`recurrence_id` comes from `originalStartTime` as the shared key on the series
clock, the event's `timeZone`: a `date` is a date key, an offset-less
`dateTime` is the key as written, and an offset `dateTime` goes through its
instant to that zone's wall clock. With no `timeZone` the value's own offset is
the clock, a degraded path since Google requires a zone on recurring events.
An instant with no key on its clock (an unresolvable zone, the second pass of a
fall-back hour) leaves `recurrence_id` absent with a warning and marks the
recurrence incomplete.

### Reading recurrence

`account/calendar/recurrence.rs` reads the `recurrence[]` array, resolving
TZIDs through the bundled tz database; the RDATE and EXDATE value rules are
bifrost-types `calendar::recurrence_dates`, shared with bifrost-caldav. Every
value is put on the series clock, the start's `timeZone` (its own offset when
it names none), as [types/calendar.md "Recurrence date keys"](../types/calendar.md#recurrence-date-keys)
defines. An
RDATE period keeps both ends and must run forwards; a nominal duration on
another clock becomes its end. Durations follow RFC 5545, so fractions, years
and months are not durations. The first RRULE is kept, matched
case-insensitively.

What a read can lose is marked at two levels:

| Loss | Effect |
|---|---|
| A value whose `VALUE` mismatches its payload or property, a malformed or empty value, a TZID the tz database can't resolve | Dropped with a warning; recurrence `incomplete` |
| A second RRULE, an EXRULE, any other line name, an untokenisable line, an RDATE or EXDATE with a repeated or multi-valued `TZID` or `VALUE` | Recurrence `incomplete` |
| A parameter on the RRULE, a parameter without `=`, any other date-line parameter (`X-`) | Not carried whole: the values still read, but the writer would drop it |

A floating guess could name a different meeting, and a copy written over
another series would make an Outlook user's meetings vanish or come back, so
those losses mark the schedule untrustworthy. Google documents no date-line
parameter beyond `TZID` and `VALUE` that changes meaning, so the third row
leaves the schedule intact. `EventCreate` reads no flag on any provider.

### Writing event times

`reject_unusable_write_times` runs before any request and, on update, before
the move:

| Input | Result |
|---|---|
| Empty or whitespace `end` on update | `end` omitted; the stored end is untouched, even when `start` is also sent |
| Empty `end` on create | `Unsupported`: an insert needs an end, and the caller must supply it |
| Empty `start` | `Request(Malformed)` naming `start` |
| Malformed nonempty start or end | `Request(Malformed)` |

`endTimeUnspecified` is not writable, so "no end" can't be written: an echoed
`None` end sends no end, and an empty end is never sent as `dateTime: ""`.
With `start` also present the end is still omitted, since an echoed start
can't be told from a move without a fetch, and Google itself refuses a move
past its stored placeholder end. Shapes are a bare `YYYY-MM-DD` for an all-day
value (the write's `is_all_day()` or an explicit conversion), RFC 3339 with an
offset for a timed one, or a local date-time beside a `timezone`. Google would
answer a bad shape with a 400, which is honest on a plain create or patch; the
local check exists for the update that also moves the calendar, where the move
has already succeeded when the patch is refused. The `timezone` name is not
validated (no tz database lookup here, and a false refusal is worse than
Google's 400), so an unknown zone plus a move can still leave the event moved
with a failed patch.

Paired bounds use the shared compatible-shape and exclusive-end validation,
each resolved in its `timeZone` so the pair orders by instant. A zoned bound
carrying an instant another provider attached (the second pass of a fall-back
hour, from JMAP or CalDAV) is written as that instant with its offset in the
zone, or UTC when a historical offset has seconds, since Google would read a
bare `dateTime` as the first pass.

A length (`EventEnd::After`) is written as the end it reaches, with days
counted in the start's `timeZone`; see
[types/calendar.md "Event length"](../types/calendar.md#event-length). Beside
a `start` it is resolved before any request and always sent. With no `start` it
runs from the stored one: the event is read, the PATCH has the read's etag, and
after a move the end is computed again from the destination's start. An end
computed that way and equal to the stored one isn't sent, unless the stored one
is an `endTimeUnspecified` placeholder. A length the start can't place is `Request(Malformed)`.

Google encodes all-day versus timed in the `date` or `dateTime` shape. A patch
with fewer than both bounds (an empty `end` doesn't count) that asks for a mode
(its `is_all_day`, else the kind of its start, else its end) is checked against
the stored mode before any move (`partial_mode_request`, `write_snapshot`).
The event is read; a differing mode, or a stored start showing neither, is
`Unsupported(EventUpdate)`, the missing bound is never filled from the read,
and the PATCH carries the read's etag (a differing caller version conflicts
before send). After a move the check runs on the move response. Changing mode
needs both bounds. This is `Unsupported`, not `Request(Malformed)`: other
providers apply the patch (CalDAV re-emits stored bounds under the new type,
JMAP sets `showWithoutTime`), so `ClientBug` would be false.

A patch with one bound is ordered against the stored other bound before any
move and again against the move response. Timed bounds compare by the
instants their values name, may be equal, and leave unresolved zones and wall
clocks in a fold or gap to Google; all-day ends must be strictly later, since
Google returns dates verbatim. An `endTimeUnspecified` placeholder is ignored
when checking a new start. A proven inversion is `Request(Malformed)`, so an
editor can refuse a bad range before the event is relocated. A patch left with
nothing to write sends no PATCH.

Create and update attendees accept only Google's `accepted`, `declined`,
`tentative` and `needsAction`. Shared `Delegated`, `Unknown` and future
statuses are `Unsupported(EventCreate | EventUpdate)` before any request, and
before an update's move. So is an attendee whose `CalendarAddress` is a
non-mailbox `Uri`: Google invites mailboxes only, and dropping the row or
inventing a mailbox would change the guest list.

Google maps `optional` independently of `resource`. Both Location and
Resource set the resource flag, which reads back as Resource. Google
[only accepts that flag when adding the guest](https://developers.google.com/workspace/calendar/api/v3/reference/events).
An organizer expects a saved booking to take effect, so `event_update`
checks a nonempty guest list against the stored event before any move.

The check matches mailboxes without regard to ASCII case and treats a
missing `resource` flag as false. Conflicting flags for the same mailbox,
`attendeesOmitted: true` or a guest without a usable mailbox cause
`Unsupported(EventUpdate)`. You can add guests, change optional attendance
or clear the list. After a move the client repeats the check on the move
response and reports the committed move if the check fails.

### Moving an event between calendars

`event_update` uses `events.move` when `EventPatch.calendar_id` names another
calendar, then patches the remaining fields at the destination. Patch-local
validation runs first, so a patch that could never apply can't strand the
event. After the move, the destination calendar and the response's event id
form the id of the PATCH and of `EventUpdated`, so an Outlook user keeps
working with the event at its new address. A move without a usable id is
`UpdatedWithoutIdentity` when it finishes the request; when fields remain, the
move is a blocking partial commit and no PATCH is sent.

The move and PATCH are separate Google requests. If the PATCH fails after the
move:

- The returned error keeps the PATCH leaf's kind, chain, hint, telemetry and
  destination scope, with support-only text that the move succeeded.
- A committed `Blocking` Moved step names source and destination ids; the
  Repeatable `Updated` primary names the destination.
- The operation recovery protects replay with `PartialCommit`, `CheckTarget`
  and `ObserveOnly` for retryable leaves, while `leg_recovery` keeps the
  PATCH's advice, a 429's deadline included. Auth, permission and terminal
  leaves keep their class with the record.
- The continuation, when recovery allows, is `event_update` with the
  destination id and the original patch, never the source id. The model has
  no typed continuation carrier.

No compensating move is issued: it would add another blind write and another
partial-failure window.

### Writing recurrence

A recurrence write always writes the `recurrence` key, and `RecurrenceEdit`
cases differ:

| Edit | Effect |
|---|---|
| None | Key omitted, recurrence untouched |
| `Set` with no rule and no dates (a copied one-off) | Dropped by `update` before the version check and snapshot planning: no change |
| `Clear` | `[]`, Google's idiom for clearing RRULE, RDATE and EXDATE |
| `Set` | Replaces the whole array |
| `Rule` | Installs the authored rule and termination, keeping every RDATE and EXDATE line verbatim |
| `End` | Changes only the one stored RRULE's termination, keeping its header and the spelling and order of other parts, and every date line |

Refusals, all before any write:

- A malformed rule (`EventRecurrence::parsed_rule`) is `Request(Malformed)`:
  users expect invalid meeting rules to fail first.
- A written rule (create, `Set`, `Rule`) whose pattern doesn't generate the
  start Google will hold is `Request(Malformed)`, judged by
  `RecurrenceRule::admits_start` on the start's wall clock in its `timeZone`,
  the patch start or the snapshot's, in `prepare_snapshot_patch` so a move
  re-judges it. Google would add the start as an extra occurrence: a user asking
  for every Tuesday from a Monday start doesn't expect a Monday meeting. An
  unjudgeable pattern or unknown zone passes.
- A start moved with no recurrence edit onto a date the stored RRULE doesn't
  select is the same refusal naming `start`, judged on the snapshot (so every
  start move reads it, and the PATCH uses its etag), and only where the stored
  start was on the pattern. A user moving a series to another weekday restates
  the pattern.
- Before that, a start moved with no recurrence edit is `Unsupported` while the
  stored array has a value keyed on the old clock: an RDATE or EXDATE, an
  RRULE with `UNTIL` or one that doesn't parse, or an unmodelled line
  (`refuse_start_move_over_clock_keys`). A 09:00 exclusion left on a series
  moved to 10:00 names no meeting, so a cancelled meeting returns. Shifting
  keys by the delta is a guess (DST, week shifts), as JMAP and CalDAV rule, so
  the caller restates recurrence with the move. `same_start` decides "no
  move": an exact echo, the same date, or the same instant in the same named
  zone; a zone change is a move, and a date-time without a zone matches only
  its exact echo. `COUNT` keeps no key, and an instance's array is empty.
- An `UNTIL` before the series start is `Request(Malformed)` on
  `recurrence.rrule` for create, `Set`, `Rule` and `End`, compared in the
  cutoff's own domain and inclusive: such a rule holds no meeting past the
  start.
- A `Set` or clear on a snapshot whose projection lost any part of a line (the
  incomplete and not-carried rows in [Reading
  recurrence](#reading-recurrence)) is `Unsupported`, as CalDAV rules: an
  Outlook user who changed only the repeat rule must not see a cancelled
  meeting return. Scalar edits stay available.
- A recurrence write whose input is marked `incomplete` is `Unsupported`
  before any request, since replayed after a repair or onto another series it
  would rewrite the array without what the read lost. `create` refuses an
  incomplete recurrence even with no rule and no dates
  ([types/calendar.md "Recurrence on create"](../types/calendar.md#recurrence-on-create)).
- A rule or clear on a snapshot naming a series (`recurringEventId` or
  `originalStartTime`) is `Unsupported`, before the move and at the
  destination: an Outlook user editing one meeting expects only that meeting
  changed.
- `Rule` and `End` refuse an EXRULE, a second RRULE, an unknown property or an
  untokenisable line. `End` refuses any `start` or `is_all_day`; `Rule`
  refuses them when the snapshot has date lines.

The writer emits each date with `TZID=` the start's `timeZone` (UTC `Z` when
the start names none, rekeyed from its offset), `;VALUE=DATE:` for a date and
`RDATE;VALUE=PERIOD:` for a period, and refuses as caller input a key it can't
convert or a backwards period. A patch with dates and no start is encoded from
the snapshot's start, so a zoned exclusion another client wrote still excludes
the same meeting after a save.

`UNTIL` uses DATE for an all-day start and UTC for a zoned or fixed-offset
start, for create, `Set`, `Rule` and `End` alike; a startless `Set` with
`UNTIL` is rendered from the snapshot's start. A floating cutoff on a zoned or
fixed-offset clock converts only when it names one exact instant; incompatible kinds and unresolvable
conversions are `Unsupported`. A rule with no stored date lines uses the
authored start when supplied. An RDATE after an `End` cutoff still adds its
meeting: an Outlook user changing the cutoff expects added meetings to remain
as saved.

The PATCH carries the passing snapshot's etag as `If-Match`, so a change after
the read conflicts, and a caller version the read proves stale is
`ConcurrencyConflict` before any write. With a move, the source is checked
before the move and the move response, the destination resource, is checked
again, rebuilt from its lines and clock, and supplies the `If-Match`; a
refusal there reports through the partial-commit path.

### RSVP

RSVP fetches the raw event, changes only the account attendee's
`responseStatus`, and sends the attendee array back with unmodeled fields kept;
it patches only `attendees`. The account attendee is the one marked
`self: true`, else a case-insensitive profile-email match. With no account
attendee, RSVP is `Unsupported(EventRsvp)`: the event state has no target.
`Delegated`, `Unknown` and future statuses are `Unsupported(EventRsvp)` before
the fetch, since Google has no safe mapping.

A dropped attendee GET returns `Retry(SameRequest)` under `EventRsvp`.
Google hasn't received a reply yet. A drop during the PATCH requires
reconciliation because Google may have sent the reply.

### Event versions

Event updates, `event_delete_if_version` and `event_rsvp_if_version` send
caller ETags as `If-Match`
([version resources](https://developers.google.com/workspace/calendar/api/guides/version-resources)).
A stale token is `ConcurrencyConflict`. Unsupported token kinds, versioned
relocations and empty versioned patches are refused before I/O, and a rejected
token is not refreshed and retried. `event_rsvp_if_version` reads the
attendees but sends the caller's ETag, even if the GET returned a newer one,
so a stale caller conflicts. Ordinary `event_rsvp` is unconditional and
keeps that lost-update window. Unversioned updates that read a snapshot
send its ETag as `If-Match`, including updates with a nonempty guest list.

### Entity tags

`bifrost_types::EntityTag` owns strong and weak classification and keeps the
original bytes; `ServerVersion::ETag` wraps it with protocol and object type,
and `ContactCard.version` and `CalendarEvent.version` hold the complete
`ServerVersion`, to pass back unchanged. Calendar caller tags use the shared
HTTP validation, since a token without a weak marker still needs syntax checks.
People source tokens use the same carrier but are opaque JSON values, where a
weak-looking prefix means nothing: HTTP validation would reject supported
contact tokens.
