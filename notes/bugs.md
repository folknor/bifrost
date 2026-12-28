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

## BUG-1197 - A dropped read before a JMAP RSVP or event delete is reported as a write to reconcile

**Reported by:** the JMAP recurrence spelling work (spar lateral).

`get_raw_event` (`crates/jmap/src/sync/calendar_ops.rs`), used by
`rsvp_if_version` and through `read_event_for_write` by the delete and
occurrence paths, maps its error with `to_acct_err(operation)`. `EventRsvp` is
`CheckAndDedupe` and `EventDelete` is `CheckTarget`, so a connection lost
during the read, before any `CalendarEvent/set` exists, derives `Reconcile`
instead of `Retry`: the user is told to check whether an answer or deletion
happened when nothing was sent. The neighbouring identity and property reads
already use `pre_write_read_error`. `get_raw_event` also serves the plain
`get`, where the override is harmless.

## BUG-1198 - JMAP meeting writes use draft-26 participant properties on RFC 8984 servers

**Reported by:** the JMAP recurrence spelling work (lateral). Read from Cyrus
source, not run.

`write_event_create` and `new_participant`
(`crates/jmap/src/sync/calendar_mapping.rs`) write
`organizerCalendarAddress` and `calendarAddress`, and
`participant_identity_addresses` (`calendar_ops.rs`) reads `calendarAddress`
only. Stable Cyrus 3.8 has `replyTo` and no `organizerCalendarAddress`, and its
`ParticipantIdentity` answers `sendTo`. A create naming an organizer would be
refused with `invalidProperties`, and an RSVP would find no matching identity.
Versions that offer the jscalendarbis capability are unaffected, since every
calendar call names it.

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

## BUG-1202 - Cancelling a filed JMAP schedule can leave two sendable drafts of one message

**Reported by:** the JMAP declined Sent copy work (lateral). Read from code.

A scheduled `draft_send` with an origination instant that keeps its Sent copy
submits a staging Email in the draft's place. If retiring the draft failed at
send time, `cancel_scheduled_send` returns the staging Email to Drafts with
`$draft` (`restore_cancel` and `settle_inner` in
`crates/jmap/src/sync/pim/filed_send.rs`) while the original is still there.
The held path retires the original first; the filed path does not, and a filed
staging Email has no keyword naming its draft.

## BUG-1203 - An edit of a restored JMAP staging Email keeps the link to the original draft

**Reported by:** the JMAP declined Sent copy work (lateral). Read from code.

`ReplacementStamp::keywords` (`crates/jmap/src/sync/pim/draft_update.rs`)
copies every stored keyword except the draft-save one, so a draft saved from a
staging Email that a cancel returned to Drafts carries
`$bifrost-sent-for-<digest>`. Once that edit is sent, a `draft_send` of a
surviving original takes it for its own earlier send, retires the original and
reports it sent. Needs the situation of BUG-1202 plus an edit.

## BUG-1204 - A restamped JMAP `draft_send` drops the draft's keywords from the sent message

**Reported by:** the JMAP declined Sent copy work (lateral). Read from code.

The staging import in `draft_send_at`
(`crates/jmap/src/sync/pim/submission.rs`) gives the staging Email only its
link keyword, `$seen` and any hold keywords. A flag, priority or custom keyword
the user set on the draft is missing from the Sent copy, while a send without
an origination instant keeps them.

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

## BUG-1206 - A huge IMAP or SMTP timeout panics

**Reported by:** the net huge-timeout work (lateral). Found by grep; not every
duration was traced to a public setting.

`Instant::now() + timeout` is unchecked in `crates/imap/src/connection/`,
`crates/imap/src/account/submission.rs` (fed by the public `with_timeout`) and
`AsyncDeadline::new` in
`crates/smtp/src/transport/smtp/client/async_net.rs`, so `Duration::MAX` as
"no timeout" panics. `checked_add` alone is not enough, since Tokio panics
rounding up an instant close to the last one: limit the duration first, as
`bounded_budget` (`crates/net/src/exchange.rs`) does. Public durations also go
unlimited into `tokio::time::timeout` (body read timeout in
`crates/net/src/net.rs`, connect timeout in `proxy.rs`, `connect_ws` in the
JMAP client); only a value computed to end within a millisecond of the last
instant panics there.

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
