# CalDAV account behaviour

This page covers what `CalDavAccount` does: discovery after the principal,
calendars and their identity, range and search paging, the event doors,
scheduling replies, and calendar sync. Shared mechanics (dispatch, the 207
reader, write outcomes, the collection kernel) are on
[dav-core.md](../dav-core.md); the iCalendar rules are on
[icalendar.md](icalendar.md).

## Opening an account

`CalDavAccountFactory::open(account_id)` runs the shared principal walk
([dav-core/dispatch.md](../dav-core/dispatch.md#principal-discovery)), then
`discover_account_for_principal` reads the calendar home, the scheduling
address set and the schedule outbox in one multi-property principal PROPFIND.
A discovery error fails the open rather than reading as absent scheduling
support. A principal naming no `calendar-home-set` is `Protocol(MissingField)`.
The scheduling address set returns every nested href.

`open` delegates to `open_with_client`, so the whole discovery-to-account path
runs against a scripted transport.

## Calendars

`calendars_list` is a depth-1 PROPFIND on the home, keeping `resourcetype`
entries that contain `calendar`. A home that is itself a calendar is returned
by that same parse, so a home with no calendar collections yields an empty
list, never a placeholder: a consumer can tell an empty backend (and reap stale
calendars) from a single calendar, and no phantom calendar is offered whose
REPORT a spec-correct server 404s. Write flags derive from
`current-user-privilege-set`, and `is_default` marks only the calendar
selected at open, both as [CardDAV](../carddav.md#address-books) does.

A `CalendarId` is the resolved collection href. `Calendar.id`,
`Calendar.native_id`, event `calendar_id`, routing and `ErrorScope::Calendar`
all carry that URL.

The default calendar is `Option<String>`, `None` when the home enumerated no
collections; addressing the home instead would send collection-less calls to
a resource a spec-correct server 404s. Only doors taking an
`Option<CalendarId>` reach the default (`event_search`, `event_create` and
legacy type-scoped cursor calls), and a call naming no calendar on such an
account fails locally with `Request(Malformed)` before I/O. `event_get`,
`event_update` and `event_rsvp` derive the collection from the resource URL
(`parent_collection_url`).

### Error scopes

Single-resource failures, dropped creates included, use `ErrorScope::Event`
with the event URL, so reconciliation names the resource to probe. The
resource kind on a 403 or 404 follows what the request addressed:

- **One event** (event GET, OPTIONS and PUT, conditional and unconditional DELETE,
  MOVE, the no-VEVENT `not_found_error`): `item_status_error` and
  `DavProtocol::item_resource`, naming `ResourceKind::Event`.
- **A collection** (PROPFIND, REPORT, sync, multiget and inventory member
  failures, discovery, the outbox POST): `status_error` and
  `DavProtocol::resource`, naming `ResourceKind::Calendar`. Only these reach
  the discovery fallback predicate.

`missing_event_error` wraps `bifrost_dav_core::not_found_error`, carrying the
id in the cause with no body text and an acknowledged attempt; the caller
attaches the event scope (`event_scope`). This differs from CardDAV's
decorated 404 on purpose (see [carddav.md](../carddav.md#contact-doors)).

## Range and search paging

`events_in_range` and `event_search` page through the shared kernel
([dav-core/collection.md](../dav-core/collection.md#paging)): a filtered
`calendar-query` REPORT asking for `QUERY_HREF_PROPS` (`Depth: 1`), sorted candidate
hrefs sliced at the watermark, then `calendar-multiget` (`Depth: 0`) of the
page only, all through `hydrated_event_page`. An omitted `limit` is
`EVENT_PAGE_SIZE` (250) resources; an unbounded default would issue
O(collection) multigets and hold every projected event in memory. Because a
recurring resource expands into one item per override, the page counts
resources, not items, and `estimated_total` is the deduplicated candidate
resource count: the local match can drop resources, and override expansion can
emit more items than resources, so it bounds neither direction. The cursor keys on the href, never the event id: the filtered
lane slices before hydration and knows only hrefs, so an event-id key would
make a lane and its degrade disagree about the boundary resource's overrides.

The walk criteria bound into the cursor:

- **Range**: the resolved calendar URL, the planned window's instants and
  dates, the viewer zone and the rendered `CALDAV:timezone` (`range_walk`,
  rendered once so the bytes sent are the bytes bound; a skipped-date plan
  binds none), and the lane that served the page (`RangeCriteria`). An
  Outlook user flipping weeks expects the view to reload, never to miss
  events. A tzdb or renderer change between pages restarts paging, the
  accepted cost. The lane binds because the two lanes admit a resource by
  different instants (below) and the slice precedes the judgement: a walk
  that switched lanes could leave behind its watermark a meeting the new lane
  would serve. A listing cursor continues on the listing without re-probing
  the REPORT; a REPORT cursor whose filter now degrades restarts paging. The
  search lane binds no lane: its local match is the same on both, and its
  prefilter is complete against it.
- **Search**: the prefilter's shape (`SEARCH_PLAN`), the calendar, the query
  as sent and `include_cancelled`.

A zero `limit` on search is answered after the cursor checks and before any
request, with no `estimated_total` and no discovery failures (see
[types/mail.md "Zero-limit search"](../types/mail.md#zero-limit-search)).

### Range queries

`EventRange::new(calendar_id, start, end, viewer_zone)` builds a first window
with no `limit` set, so the 250-resource default applies. A bound under a
known zone is resolved once and the range is planned once
(`EventRange::window`), feeding both the server filter and the local guard;
the wire's whole-second end rounds up. Invalid bounds fail locally before a
REPORT. The query encoder accepts one-sided ranges.

The window is the viewer's (`EventRange::viewer_zone`): a floating or date
bound is the viewer's wall clock or start of day, and the query carries a
`CALDAV:timezone` (RFC 4791 section 7.3, after the filter) whose VTIMEZONE is
the viewer's zone,
so the server reads floating times and dates on the viewer's clock (section
9.9). That VTIMEZONE (`viewer_timezone_calendar`) holds the zone's whole
history up to ten years past the window end, as discrete observances: a
recurring master whose DTEND crossed a transition years earlier fixes the
duration its in-window occurrences inherit. A master more than ten years
after the window shaping an in-window occurrence (an RDATE before its own
DTSTART) is the accepted residue. A
pair of dates the viewer's zone skipped (Samoa's 2011-12-30) has no instant, so
it goes to the listing fallback, whose guard matches all-day rows by label.
The client resolves the request bounds and sends UTC `start` and `end`;
`CALDAV:timezone` governs only how the server reads floating times and dates
in stored events.

The local guard is `RangeWindow::admits`, shared with JMAP and documented in
[types/calendar.md "Row guard"](../types/calendar.md#row-guard).
CalDAV runs it per resource (`select_range_resource`): a resource is kept
whole, master and overrides, when any of its events is admitted, and dropped
whole otherwise, since dropping a moved-out override while keeping its master
would let an expansion put the meeting back. The guard applies RFC 4791
section 9.9's two overlap shapes, and a VEVENT with no `DTEND` and no
`DURATION` is judged by the end RFC 5545 section 3.6.1 implies
(`fill_implied_ends`) while its projected `end` stays `None`. It retains
recurring masters (RRULE or RDATE), floating times, unresolved zoned times and
unknown ends for the provider's decision: `UNTIL` bounds occurrence
starts, not ends, and explicit dates can extend a series. Discarding a matching meeting is
worse than an extra candidate.

Which instants the guard reads depends on the lane:

- **REPORT lane**: only explicit offsets, never the instants attached to TZID
  wall clocks. A server resolving a known name by its own rules can disagree
  with the resource's definition, and a meeting it matched is not dropped.
- **Listing fallback**: the attached instants (the resource's definition, or
  the tz database through the Windows alias table, which can disagree with a
  server's own Windows mapping in a narrow window). With no server match to
  defer to, ignoring them admitted every zoned meeting into every window. An
  unevaluable definition attaches none and the event is retained.

### Search

Non-empty `event_search` and `event_autocomplete` run four `calendar-query`
REPORTs asking for `QUERY_HREF_PROPS`: text-matches over summary, description
and location, and an ATTENDEE presence test (an empty `prop-filter`). Their
union is the prefilter; `event_matches` over the hydrated page is the
authority. The local match reads projected fields and folds case with full
Unicode rules where `i;unicode-casemap` sees raw properties, so the three
text legs are sent the query's inert run rather than the query as typed, and
a query with none lists the calendar
([dav-core/collection.md](../dav-core/collection.md#filtered-queries-and-the-degrade)
states the rule and the servers it is complete against). The attendee leg
carries no text because the local match reads a `mailto:` attendee
percent-decoded while the server sees the URI as stored, and a producer may
encode any byte of it, so no query spelling covers every server; a user
searching for a colleague's address expects that colleague's meetings. The
cost is that every event with an attendee is a candidate, so search pages can
be sparse or empty before a match.

An empty search lists the collection (match-all), as does a server refusing
the text filter or cutting a leg short at its result limit (a top-level `403`
or `507` naming `DAV:number-of-matches-within-limits`, or a 207 whose
request-URI response carries `507`); that condition degrades only in the
shared href-query leg, where a listing fallback exists. A text leg that
fails outright lists too when the listing may answer for it, and otherwise
fails the search, so a page is never sliced from a candidate set missing a
leg ([dav-core/collection.md](../dav-core/collection.md#filtered-queries-and-the-degrade)).
The range lane
degrades the same way, and its cursors bind `RANGE_PLAN` so a cursor minted
from a truncated candidate set restarts. Rebaseline repair cannot list
instead (the PROPFIND names tasks too), so a result limit there is
`Unsupported`.

`event_autocomplete` enumerates the candidates once and hydrates batches until
it holds `limit` local matches or the candidates run out, rather than returning
the first page, which a generous prefilter can leave empty.

`include_cancelled` is honoured by a local filter: when `false` (the default)
`Cancelled` events are dropped from the local match, since the server text
match is advisory and a degraded listing would lose a server-side status
filter anyway. `estimated_total` stays the server's candidate count.

## Event doors

- **`event_get`**: a direct GET of the resource.
- **`event_create`**: a PUT to a UUID-backed `.ics` path with
  `If-None-Match`; see [icalendar.md](icalendar.md#zones-on-create).
- **`event_update`**: fetches the resource, applies `EventPatch` through the
  splice, and PUTs with the precondition from
  [dav-core/writes.md](../dav-core/writes.md#validators-and-preconditions).
  Every field is compared with what the event shows
  ([icalendar.md](icalendar.md#echoes-and-empty-values)), so a form that sends
  the whole event back edits only what the user changed. An update that changes
  nothing sends no PUT, and beside a move it is a move-only patch. A caller
  version is then answered by the strong tag of the GET
  (`verify_unwritten_version`): another tag is `ConcurrencyConflict`, and a
  weak or missing one, which RFC 4791 section 5.3.4 doesn't allow, is
  `Unsupported`.
  Capabilities advertise `MutationConcurrency::ExpectedVersion` for it and
  `event_delete_if_version`. A recurrence-qualified id updates its override
  ([icalendar.md](icalendar.md#event-ids-and-vevent-selection)).
- **`event_delete`**: an unconditional DELETE under the shared rule
  ([dav-core/writes.md](../dav-core/writes.md#delete)); the conditional door
  is `event_delete_if_version`.
- **`event_rsvp`**: below.

`event_update` returns `EventUpdated` with the URL where the write was made,
the relocation's URL for a move; an in-place occurrence edit keeps its
recurrence key.

### Moving an event between calendars

A `calendar_id` that differs from the event's own collection
(`event_calendar_url`) relocates the resource through
[dav-core/writes.md "Relocation"](../dav-core/writes.md#relocation); a patch
restating the current calendar is an ordinary update in place. "Differs" is
`same_dav_url`, so a restated id in another spelling is not a move (a MOVE
onto its own collection would earn a spurious 412 from `Overwrite: F`).
Whether content changed is the writer's answer: `patch_to_ical` returns no body
when every field says what the event shows, and the relocation then has no
content write after it to fail. Moving the edits along
keeps the recurrence-replacement guard sound, since the guard inspected the
body that is replaced.

### Scheduling replies

`event_rsvp` answers for a series or a standalone meeting, or for the one
occurrence a user was invited to. That one is stored as a lone override, the
event of the bare URL. The listing and `event_get` give that override a
qualified id. Either id works when the server sends the reply. The client
checks the key on GET and refuses a qualified id with `Unsupported` if the
resource also contains other events. A user answering one invitation expects
only that occurrence to change.

For explicit delivery of an occurrence reply the client returns
`Unsupported` before the POST, because
its reply carries no `RECURRENCE-ID` and would answer for the entire series.

`event_rsvp` selects the one invited attendee whose address matches the
principal's `calendar-user-address-set`. An email-like Basic username
supplies the address when discovery yields no usable identities. See
[Replies](icalendar.md#replies) for address matching and serialization.
If zero or several rows match, the method returns `Unsupported`. An Outlook
user expects to answer for the identity the organizer invited.

`pim_methods.event_rsvp` requires a usable calendar-user address and a
non-blank `schedule-outbox-URL`. A plain RFC 4791 store advertises `false`.
The method checks the same prerequisites before fetching the event.

A dropped event GET or OPTIONS probe returns `Retry(SameRequest)` under
`EventRsvp`. Neither request sends a reply. An in-flight drop on the outbox
POST or event PUT requires reconciliation.

An Outlook user expects each RSVP to send one answer. The organizer's
`SCHEDULE-AGENT` determines who sends it (RFC 6638 sections 3.2.2.3 and
7.1). The attendee's agent doesn't control replies.

- **SERVER or absent**. The client sends OPTIONS to the event URL. With
  `calendar-auto-schedule` in the DAV response header, the client only
  PUTs the updated event. The server sends the reply when `PARTSTAT`
  changes. A failed PUT has no prior submission to record. An answer the
  event already holds sends no PUT, since the server would send nothing. With
  `calendar-access` or `calendar-schedule` alone, the client uses the
  explicit outbox. A failed or inconclusive probe stops before any write.
- **CLIENT**. The client uses the explicit outbox.
- **NONE, unknown or conflicting agents**. The client returns
  `Unsupported` without writing. A local edit alone would suggest the
  organizer received an answer.

For explicit delivery, the client posts an iTIP `METHOD:REPLY` with the
invited address as `Originator` and the organizer as `Recipient`.
The outbox POST and the local PUT are separate operations. The PUT requires
HTTP 200, 201 or 204 from the outbox. When a schedule-response body is
present, the organizer's entry must report successful submission. See
draft-desruisseaux-caldav-sched-04 section 6.1.4. An answer the event already
holds is sent again, since the user asked for it, and needs no PUT. A recipient
refusal stops
the RSVP before the PUT. A temporary delivery failure (5.1) permits retry.
A missing, ambiguous, pending or unreadable result requires reconciliation
scoped to the event, as does an inconclusive HTTP status such as 202. The
user expects the organizer to have been told before the local event shows
their answer.

Every failure after a confirmed POST records a committed `Blocking` `Submitted` effect
scoped to the event; the PUT primary is `Repeatable` `Updated`, and local
patch or encoding failures are effectless. A local refusal stays terminal
with its record. A retryable PUT projects `PartialCommit` with `CheckTarget`
and `ObserveOnly`, keeping the PUT timing and the leaf's own evidence.
See [Partial commitment](../error-model.md#partial-commitment) for the
replay rules.

### Unsupported doors

Mail, contact, filter, blob, push subscription and settings methods return
`Unsupported` stamped `Protocol::CalDav`. A versioned relocation carries
`ConditionalRelocation`, and a recurrence replacement over overrides
`DataRepresentation`.

## Calendar sync

Each discovered calendar is one `CursorScope::FolderType` with
`ObjectType::CalendarEvent` ([dav-core/collection.md](../dav-core/collection.md#sync-scopes-and-cursors)),
so an account with three calendars has three cursors.

`discover_topology` reports one namespace in the `caldav` family, key
`configured`, scoped to the engine account, identifying the configured lane
across opens independent of the home URL. The family is authoritative. An
enumerated empty home is complete; refused resource types, unusable hrefs, or
advertised homes outside the selected one leave it incomplete while known
scopes are still listed.

### The VEVENT-filtered listing

A calendar may hold VTODO and VJOURNAL resources (RFC 4791 leaves that to
`supported-calendar-component-set`, which many servers never restrict), and a
PROPFIND names no component type. So the snapshot lanes (establishment,
inventory, polling fallback) use `list_event_hrefs_filtered`: a
`calendar-query` with a bare VEVENT `comp-filter`, no time-range and
`QUERY_HREF_PROPS` (no `calendar-data`), the same `calendar_query_body` as the range lane, at the
PROPFIND's one round trip. A server refusing the filter degrades to the
unfiltered depth-1 PROPFIND; a narrower listing is safe only when the server
applied the predicate, because the diff reports a dropped event as a deletion.
The 405 degrades too, since a store refusing REPORT would otherwise fail every
establishment.

`sync-collection` (RFC 6578 has no filter grammar) and the degrade PROPFIND
cannot filter, so both ask for `getcontenttype` and read RFC 4791 section
5.2.6's `component=` parameter (`declared_non_vevent`), as positive evidence
only. A `component=` naming anything but VEVENT drops the member from the
degrade listing and marks a sync entry (`non_vevent`) so `apply_sync_report`
treats it as absent, removing it with a `Destroyed` if an earlier poll let it
in. A bare `text/calendar` or no content type admits the member.

On servers that emit no `component=`, a VTODO created or modified between
token polls is reported once as a created or updated event that hydrates to
nothing and then sits in the snapshot; the leak is bounded to resources
touched during a token-backed poll. The degrade lane has the matching cost
there: a transient 405 lists the tasks as `Created`, and the next filtered
REPORT reports them `Destroyed`. A filtered listing cut short by the server's
result limit (`MatchLimited`) takes the same degrade and the same admission,
for as long as the calendar stays over the limit. That cost is the price of a
degrade that must not drop real events. The rejected alternatives: a filter
query after the sync report cannot tell "not a VEVENT" from "created after
the query"; a listing-plus-filter pair costs two round trips per creating
poll; and subtracting what a VTODO or VJOURNAL `comp-filter` names from the
degrade listing can drop a real event (a server ignoring the filter, or a
task replacing an event at the same href between the two requests), and can
empty a listing into the empty-against-populated guard. A task shown as an
event that hydrates to nothing is a smaller harm to an Outlook user than a
meeting reported deleted.

### Establishment and polling

`establish_initial_cursor`, inventory and tokenless polling read the collection
`sync-token` with a depth-0 PROPFIND before listing event hrefs and etags.
When a complete listing has a candidate token, a second depth-0 read must
confirm it. If the token changes or disappears, the cursor keeps the sorted
snapshot without a token and the next poll lists again. Otherwise an event
added after the first read and deleted before the next poll could stay on the
calendar indefinitely. Overlapping establishments use the shared seeds
([dav-core/collection.md](../dav-core/collection.md#establishment-seeds)).

`changes_stream` uses `sync-collection` when the cursor has a token, with
`Depth: 0` (RFC 6578), applying returned members to the snapshot and emitting
created, updated and destroyed changes:

- **Per-member status** comes from `member_status_code`
  ([dav-core/multistatus.md](../dav-core/multistatus.md#member-status-precedence)).
- **404 or 410**: an explicit deletion. A member marked non-VEVENT is also
  removed (below).
- **Any other non-2xx** (403, 507, 503): the server declining to report on
  that member, so the prior entry is kept untouched. An upsert would record an
  etag-less entry and emit a change nobody observed, then a second one on the
  next poll.
- **Matching**: each report builds a hash index of `DavHrefKey`s from the
  snapshot once; an exact spelling wins, and an equivalent one reuses the
  first sorted existing native id without rewriting published ids.
- **Historical aliases**: before the first report, a cursor holding several
  spellings of one event keeps the first sorted one. The others are reported
  destroyed and the kept one updated, since the copies can hold different
  versions. A report lists only changes, so nothing later would retire them.

The collection's own response is removed first (`take_collection_response`):
the REPORT asks for `getetag` and `getcontenttype`, nothing that marks a
collection, so it would otherwise become a phantom
`Created`. Its status is the RFC 6578 section 3.6 truncation marker: a 507
says the server returned part of the change set and the accompanying token
records that progress, a valid continuation point. `changes_stream` drains a
truncated result by re-issuing with each returned token until one comes back
untruncated, bounded by `SYNC_TRUNCATION_ROUNDS` and stopped early if the
token repeats. At the cap the next poll resumes from the last confirmed token.

An incomplete REPORT, a refused member or a missing token stops the drain.
A missing token also triggers a warning. If that round changed the snapshot,
the cursor keeps the changes and drops the token so the next poll compares
a full listing. The same rule applies if the server repeats the input token
despite reporting changes. A round that changed nothing can retry from its
input token.

An expired token, reported as 403 whose `DAV:error` document names
`DAV:valid-sync-token` (read structurally, see
[dav-core/collection.md](../dav-core/collection.md#filtered-queries-and-the-degrade);
a 403 merely mentioning it in prose is a refusal) or as 410, is
`SyncState(CursorInvalid)` scoped to the same
`CursorScope::FolderType { folder, ty: CalendarEvent }` discovery returns,
because the engine matches restart scopes exactly; an enterprise user's
expired token must restart that calendar, not fail every poll.

Without a token, polling diffs snapshots under the shared observation
decisions, refreshing the token with a depth-0 `sync-token` PROPFIND. A live
poll certifies a checkpoint-bearing `CaughtUp` after a successful,
untruncated sync REPORT with a usable token (quiet responses included) or a
complete tokenless listing. Refusals, a token change during the listing, a
missing REPORT token and an unfinished drain yield no frontier.
A rebaseline requires the VEVENT-filtered listing; when the
collection has a token, reads before and after the listing must agree, so
continuation from the earlier token covers every repair sighting. A refused
filter or a moving token terminates the attempt. Without a token the
replacement starts in snapshot-diff mode.
