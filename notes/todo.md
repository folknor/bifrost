# TODO

## What belongs here, and what does not

This file holds OPEN work: defects to fix, decisions the repository owner
has not made, and ruled work that has not landed. Nothing else.

- **A completed item is DELETED**, never annotated DONE or CLOSED. Its
  "what" is in the code and `reference/`; its "why" is in git history.
- **A known limit, an accepted non-defect, a deliberate trade, a coverage
  boundary, or a "do not re-file this" marker does NOT go here.** It goes
  to an inline comment at the code it describes - the function, constant,
  match arm or test whose behaviour it explains - written so the next
  reader of that code understands the limit, why it is accepted, and what
  would change it. Where a consumer relies on it, it is also stated in the
  crate's `reference/` doc. A bullet in this file is invisible from the
  code, and every past close-out has had to move such bullets there by
  hand; put them there directly.
- **A rejected proposal gets the same treatment**: a comment at the code
  the proposal would have changed, stating the ruling and its condition
  for re-raising. Code comments never cite `notes/` paths.
- Verify every item against the code before working it. This file has no
  truth guarantee; `reference/` and passing tests are authoritative and a
  finding that contradicts them loses. Fix only what is named and
  confirmed; breaking, renaming or moving published API is fine, but "it
  has no users" is never a reason to remove a capability. A shared-crate
  change (`types`, `net`, `sasl`, `sync`) is verified with the
  full-workspace `brokkr check`, never `-p`.
- An existing test you must modify is a red flag; justify it explicitly.

The order below is a priority triage of the findings taken at face value,
not verified against the code. Verification happens when an item is worked.

## Rulings, 2026-12-06: nothing below waits on the owner

The owner has ruled that **no entry in this file needs an owner decision**.
Wherever an entry below says "needs a ruling", "ruling wanted", "decide",
"the owner's call" or "unbuilt unless the consumer wants it", read it as
**build it**. Settle each open behaviour question with the AGENTS.md
yardstick (what an enterprise Outlook user would expect), and record the
choice and its reason at the code and in the crate's `reference/` doc. Where
an entry carries a "Recommendation (yardstick, not a ruling)", that
recommendation is now the ruling. Verify every entry against the code
before working it, as always.

Specific rulings:

- **Entries blocked on a live probe (section 2, the Gmail `internalDate` and
  `draft_send` Date checks):** still blocked until those probes can run.

## 1. Priority

Items that leak something or report success for something that did not
happen, plus one surface gap that matters if the consumer relies on it.

- **A DAV server with counter sync tokens may resume a recreated collection
  from its orphaned row.** A lost ingress retirement leaves the deleted
  scope's row; IMAP (UIDVALIDITY) and the never-reusing id providers reject
  or never meet it (`SyncControl::retire_at_ingress`), and a DAV server is
  meant to reject a token it did not issue for the collection (RFC 6578). A
  server whose tokens are a per-collection counter restarted by a recreate
  (suspected of SabreDAV-family servers, not verified) may instead answer an
  old token newer than its own with an empty change set, so the recreated
  calendar or address book would sync nothing until its counter passes the
  old one. Needs a live check against such a server; a fix would compare the
  collection's current `DAV:sync-token` to the cursor's on resume where the
  server's tokens are known to be ordered.

## 2. Blocked on a live probe

Nothing hermetic can settle these.

- **Graph scheduled sends: live Exchange Online verification.** Cancel,
  reschedule and listing (`crates/graph/src/account/pim/scheduled.rs`) rest on
  reports, not on a run of our own (`reference/graph/mail-writes.md`
  "Scheduled send"): a held message stays `isDraft` under the same id with
  `mfSubmitted` set, refuses PATCH and move, and stops when deleted. Probe
  those, plus the server-side copy with its deferred time moved, and that
  delivery moves it to a new id.
- **JMAP recurrence spelling: verify the property check against live servers.**
  `settle_rule_spelling` (`crates/jmap/src/sync/calendar_ops.rs`) and the Cyrus
  jscalendarbis capability rest on upstream source. Check that a legacy-only
  server refuses an unknown `/get` property with `invalidArguments`.
- **JMAP participant spelling on RFC 8984 calendar servers: verify against
  live Cyrus.** Reading and writing guests and organizers as `sendTo` and
  `replyTo` method maps rests on Cyrus source (`reference/jmap/calendar-contacts.md`
  "Participant spelling"). On Cyrus 3.8 or 3.12, create and edit a meeting with
  guests, answer it, and check that the server sends the invitations and
  replies.
- **JMAP delegate RSVP: verify the owner rules against live Cyrus and
  Stalwart.** How `participant_identity_addresses`
  (`crates/jmap/src/sync/calendar_ops.rs`) finds the calendar owner rests on
  server source (`reference/jmap/calendar-contacts.md` "RSVP"). As a delegate on
  a shared calendar, with both people invited, answer the invitation and create
  a meeting in the owner's name: check whose row changes and that the reply and
  invitations are sent, on Cyrus also with the calendar's `shareesActAs` left at
  its default.
- **Graph contact rename: do the name parts follow?** A `display_name` patch
  PATCHes `displayName` alone (`crates/graph/src/account/contacts.rs`), and the
  read selects no `givenName` or `surname`. Rename a contact that has both and
  check what Exchange and Outlook then show and sort by. If the old parts stay,
  other clients show the old name.
- **Google contact names: verify against live People.** Writing a name rests on
  the documentation (`reference/google/calendar-contacts.md` "Contact fields").
  Check that a whole name in `givenName` comes back undivided and how Google
  Contacts sorts it, whether `unstructuredName` alone would be stored and
  split better, which parts `displayName` shows and with what commas, and that
  a contact linked to a profile can be renamed.
- **Google contact notes: verify `contentType` against live People.** Check
  that a note sent as `TEXT_HTML` is stored and shown as HTML, that one sent as
  `TEXT_PLAIN` over it shows its text as typed, and which type Google Contacts
  gives a note written there.
- **vCard 2.1 writes: verify against another client.** An edit of a 2.1 card
  writes 2.1 forms, checked against the specification and bifrost's own reader
  only (`reference/carddav.md` "Writing a vCard 2.1 card"). Edit such a card on
  a server that stores it unconverted, then open it in the client that wrote
  it: non-ASCII and multi-line text, the preferred entry, a label outside the
  2.1 word set and an inline photo.
- **Graph public-folder mail writes over EWS: live Exchange verification.**
  The chain is built and hermetically pinned; these remain unverified and
  need a live EWS-enabled server (behaviour is described in
  `reference/graph/mail-writes.md`):
  - Does `UpdateItem` with `AlwaysOverwrite` and no `ChangeKey` succeed for
    `IsRead`, `Flag` and `Categories` on public-folder items?
  - Does `NeverOverwrite` with the caller's `ChangeKey` enforce the guard for
    these fields, per-user read state included? The versioned bulk flag door
    and the versioned public move stay closed until it does.
  - Does Exchange advance the `ChangeKey` on per-user read-state changes in
    public folders? Poll convergence compares the flag hash alongside it.
  - Cross-content-mailbox `MoveItem`: do source routing headers suffice, and
    does the public-side header pair work in each of public to public, mailbox
    to public and public to mailbox?
  - Is a shared-mailbox key accepted for REST mail also accepted by
    `/users/{key}/translateExchangeIds`?
  - Concurrent category-edit conflict behaviour under `NeverOverwrite`.

- **EWS public folders: does `FindItem` page on the internet article
  number?** A dense window (1,000+ rows of one segment stamped within one
  second, as bulk imports and migrations do) is read on
  `PR_INTERNET_ARTICLE_NUMBER` (`0x0E23`, `window_walk` in
  `crates/graph/src/account/public_folder.rs`). On a live public folder,
  including a bulk-imported one: does every item carry it, unique within the
  folder and fixed while the item stays; does `FindItem` project it as an
  `Integer` extended property, sort on it and restrict on it with
  `IsGreaterThanOrEqualTo` and `Exists`; and does a negated `>=` on a sort
  time complement the same `>=` exactly? A no anywhere leaves a dense window
  at the crate's limit (fail-safe, not a skip), and the walk then needs
  another unique key.

- **EWS: does an occurrence's `ChangeKey` equal its recurring master's?**
  Microsoft's `RecurringMasterItemId` page says a master and a single
  occurrence share the change key. If a live server confirms it (and says
  what exceptions do, and whether a series-zone edit changes it), public
  calendar hydration (`crates/graph/src/account/calendar_public.rs`
  `hydrate` and `get`) could detect an instance and master read across a
  series edit and retry once; today that race is an accepted limit.
- **Google ordered range reads: are cancelled rows without a `start` all
  there?** `events_in_range` (`crates/google/src/account/calendar.rs`) sends
  `orderBy=startTime` with `showDeleted=true`. Google accepts the request, but
  guarantees no `start` on a cancelled row, and nothing shows whether ordering
  omits such rows. On an unchanged live calendar holding a cancelled occurrence
  and a deleted standalone event, walk one window to its end with and without
  `orderBy` and compare raw ids both ways, live events included. If only the
  unordered walk returns some tombstones and it loses nothing, drop `orderBy`
  from the range read; if neither walk returns one, look at the time bounds and
  Google's deletion rules instead. Also check that a search with
  `include_cancelled` (the same parameters plus `q`, no time bounds) is
  accepted, using a cancelled event that still has searchable text.
- **Graph EWS public-folder keyset walk: unverified server assumptions.**
  Repair, establishment and the full scan of a public mail folder now read by
  keyset (`keyset_walk`, reference/graph/public-folders.md "Keyset walk"),
  resting on: every item carries `DateTimeCreated`; neither
  `DateTimeReceived` nor `DateTimeCreated` changes while a row stays in the
  folder, and a row never gains or loses `DateTimeReceived`; an ascending
  sort with a `>=` restriction on either is consistent across queries within
  the one-second step-back (no rendering that rounds up by more); a
  cross-folder move gives the item a new `ItemId`. Probe each on a live
  Exchange Online and on-premises public folder. The older fence idea
  (`PidTagLocalCommitTimeMax` plus `PidTagDeletedCountTotal` via
  ExtendedFieldURI on GetFolder, equal before and after a walk) would let a
  repair claim one state; whether EWS returns them on a public folder and
  whether equality certifies an unchanged mail projection are also unprobed.
- **Graph event delta without `$select` may not return `changeKey`.** Event
  inventory and changes pages no longer send `$select` (Graph documents it as
  unsupported on event delta) and receive Graph's default delta property set.
  If that set omits `changeKey` or `recurrence`, the event fingerprint degrades
  to `Unavailable`.
- **Graph default contacts book syncs through `/me/contacts/delta`.** Discovery
  now emits the default book under its synthetic `contacts` id, and
  `GraphScope::delta_path` maps it to `{prefix}/contacts/delta`. Graph's
  contact delta page documents only `contactFolders/{id}/contacts/delta`; the
  SDK metadata binds `delta` to the contacts collection, but it is unprobed.
  If it 400s, resolve the default folder's real id (for example from a
  child folder's `parentFolderId`) and use the folder path.
- **Graph KQL `category:` may not be exact category membership.**
  `crates/graph/src/account/pim/search.rs`. `SearchFilter::Labeled` is
  `categories/any(c:c eq ...)` on `$filter` but `category:"..."` on `$search`
  (forced by a From/To, attachment-name or raw-KQL sibling). Graph's message
  `$search` property list does not name `category`. Probe a mailbox with
  categories such as "Red", "Dark Red", "red" and a multi-word name, and
  record for `category:"Red"` and `NOT category:"Red"`: exact, false
  positives (phrase or word match), false negatives, or inconclusive (a few
  passing cases do not prove arbitrary names exact). Exact: nothing to do.
  Otherwise the remedies are refusing `Labeled` on the KQL path (removes the
  "from X with category Y" search, so the owner's call) or a superset query
  that drops the label restriction, fetches `categories` and evaluates the
  original tree exactly, counting raw rows against the 1,000-result cap.

- **Google `originalStartTime` with an offset and no `timeZone` is keyed on
  that offset.** `recurrence_id` (`crates/google/src/account/calendar.rs`)
  puts such a value on its own fixed-offset clock. If Google ever omits
  `timeZone` here while serializing the offset in UTC (`07:00Z` for the Oslo
  series' 09:00 slot), the key names 07:00 on a clock the series is not on.
  Probe: a recurring Oslo event's moved and cancelled instances, recording
  whether `originalStartTime.timeZone` is always present and which offset
  `dateTime` carries.

## 4. Product and design work

Product, API-shape and error-model work. None is a live defect on its face.
All of it is ruled (see "Rulings, 2026-12-06" above): decide open questions
by the yardstick, then build.

### Recurrence date keys

- **Live probe: which clock Exchange expands a Graph series on when its
  range zone and creation zone differ.** `event_from_graph`
  (`crates/graph/src/account/calendar.rs`) projects a timed master in
  `recurrenceTimeZone`, else `originalStartTimeZone`, and keys occurrences on
  `originalStartTimeZone` (they carry no range). When both resolve and differ
  the master and its exceptions' keys are on different clocks; this is an
  accepted limit in `reference/graph/calendar-contacts.md`. Probe: create a series, move it to
  another zone so `recurrenceTimeZone` diverges, read the server-expanded
  `originalStart` values across a DST boundary and a date boundary. If master
  metadata decides the right key, hydrate the master by `seriesMasterId`.
  Also check whether an echoed projected start, now an
  IANA-named wall clock, round-trips through the restart path without
  rewriting the range.
- **The Graph Search API lane's series clock is assumed, not pinned.**
  `search_with_graph_api` (`crates/graph/src/account/calendar.rs`) sends no
  `Prefer`, and `occurrence_key` and the series-zone master projection assume
  its rows arrive on the clock the code comment and `reference/graph/calendar-contacts.md` name
  ("the zone Graph sent on the Search path"). No test drives a Search-lane
  master or occurrence with an `originalStart`, so a Search hit on a
  non-UTC series could key off its master unnoticed. Needs a live check of
  what the Search API returns, then a scripted test. (GRAPHMASTER accounting.)

### New capability

- **Gmail Sent view may show the server's clock, not the `Date`.** Gmail
  hydration maps `Message::date` from `internalDate`
  (`crates/google/src/account/pim/hydrate.rs`), while IMAP reads the `Date`
  header and JMAP prefers `sentAt`. A Gmail send stamped with an earlier
  `origination_date` therefore carries it on the wire but may list at the
  submission time in the user's own Sent folder. Needs a live check of what
  `internalDate` holds for a `messages.send` with a supplied `Date`, then a
  decision on which clock `Message::date` means across providers.
- **Gmail `draft_send` and `Date`.** Google drafts are rendered without a
  `Date` and handed to drafts.send as stored. If a live probe shows Gmail
  keeps a missing `Date` missing in the sent copy, `draft_send` could fetch
  the draft and pass replacement `message.raw` stamped with the send time
  in the same drafts.send call.
  **Recommendation (yardstick, not a ruling):** if the probe shows the Date
  stays missing, do it; a sent message without a Date shows wrong or blank in
  recipients' clients. Still blocked on the probe.

- **Graph contact moves are unprobed against Exchange.** `contact_update`
  moves a contact by PATCHing `parentFolderId` alone (Graph has no contact
  `move` action) and verifies the answered parent, so an ignored move is an
  error, never a false success. A live probe should confirm that Exchange
  honours the PATCH, keeps properties bifrost does not project, rejects a
  stale `If-Match` on the move, and whether the id changes. Also unprobed: the
  move and field legs address the contact as `{prefix}/contacts/{id}` in any
  folder, as every Graph contact read and write already does, where Graph
  documents folder-qualified routes for non-default folders.
- **No door lists the JMAP messages that need `abandon_scheduled_send_claim`.**
  A held or claimed Email whose submission the server no longer lists shows up
  only by refusing changes. The likeliest route is a send without a Sent copy
  after which the app closes before the settlement pass and stays closed for
  more than three days: Stalwart 0.15.5 and 0.16.27 no longer list the
  submission then, and the sent message stays in Drafts. An unanswered
  replacement create is another. So is a send without a Sent copy whose answer
  was lost and which the user then cancels in another client: the hold names no
  submission, so the sweep does not return the message, although it never went
  out. The public flags hide the `$bifrost-` keywords and
  `scheduled_sends_list` returns pending submissions alone. An app can offer the
  release only once the user runs into the message, and one that another client
  moved out of Drafts is hard to find. The sweep
  (`crates/jmap/src/sync/pim/schedule_claim.rs`) already visits these Emails, so
  the listing could return the ones it leaves without a live submission.

### Proposals

Not defects.

- **Compile the `bifrost-jmap` Account layer always.** `mail`, `blob`, `quota`,
  `websockets`, the implicit `tokio` and `debug` name internal code, and the
  only public module is `sync`, so with default features off a build can export
  nothing. Keeping only `contacts` and `calendars` as features would make zero
  features the mail-only Account and drop most of the `cfg` gates and the
  `sync`-off `allow(dead_code)`. Every `features = ["sync"]` line in a
  dependent would have to go, and each removed feature must lose its gates too
  (some are in `client_ws.rs`), or behaviour compiles out silently.
- **IMAP LIST-MYRIGHTS (RFC 8440).** On servers advertising it, shared-folder
  discovery could ask `LIST "" "<prefix>*" RETURN (MYRIGHTS)` once per prefix
  instead of a LIST plus MYRIGHTS bursts. Needs the capability, a typed return
  option, admission, MYRIGHTS classified as solicited by LIST, and the ordinary
  probe for folders whose rights the server omits.

- **A rule-only recurrence edit is refused beside times that did not change.**
  `RecurrenceEdit::Rule` is refused on a series with stored dates as soon as
  the patch has `start` or `is_all_day`, whether or not either changes anything
  (`validate_partial_recurrence` in `crates/jmap/src/sync/calendar_mapping.rs`,
  which also counts edited occurrences; Google's check is in
  `crates/google/src/account/calendar.rs`). A form that sends every field
  cannot change how often a series with one cancelled meeting repeats, and
  ratatoskr's `input_to_event_patch` is reported to send both fields beside a
  `Rule`. `reference/types/calendar.md` "Rule-only and end-only edits" states
  the refusal, so changing it changes the shared contract: the JMAP encoder
  already tells a kept start from a moved one (`keeps_start`), and each
  provider would need the same test.

- **Use the shared answer for an unwritten version on CardDAV.**
  `verify_unwritten_version` exists in `bifrost-dav-core`
  (`crates/dav-core/src/error.rs`), which CalDAV calls, and again as a private
  function of the same rules in `crates/carddav/src/account.rs`. CardDAV should
  call the shared one and drop its own.
- **Share the street-line placement rule.** `edit_street`
  (`crates/carddav/src/vcard/entries.rs`) and `place`
  (`crates/google/src/account/contacts/entries.rs`) state one rule twice: a
  paired line keeps its member, another goes to the street, and all go to the
  street when the order breaks. It belongs beside `pair_lines`
  (`crates/types/src/contact/entries.rs`).

## 5. Low priority

Narrow edge cases, audits with no known defect, and design work.

- **Stale doc comment on the CardDAV search cursor.** Above
  `contact_search_criteria` (`crates/carddav/src/account.rs`) two doc comments
  run together, both opening "The digest a `contact_search` page cursor is bound
  to". The first omits the candidate plan; merge them.

- **Stale doc on `SendRequest::origination_date`.** It says that JMAP
  `draft_send` "cannot restamp a stored draft and leaves its Date as stored"
  (`crates/types/src/compose.rs`). It sends a restamped copy, except for a
  DKIM-signed draft or one whose schedule cannot name it, as
  `Account::draft_send` documents.

- **Misplaced doc comment in bifrost-dav-core.** In
  `crates/dav-core/src/dispatch.rs` the doc comment and `#[must_use]` of
  `delete_target_already_gone` are attached to `struct Evidenced`, and the
  function has neither.

- **Misplaced doc comment in the JMAP client.** In `crates/jmap/src/client.rs`
  the doc "Re-fetch the session and republish everything derived from it." sits
  on `observe_refusal_capabilities`, not on `refresh_session`.

- **JMAP draft doors on an account without Submission ignore staging Emails.**
  `settle_stagings` (`crates/jmap/src/sync/pim/staged_send.rs`) returns at once
  there, so `draft_update` edits a draft whose staging Email records in its
  accepted marker that the message was sent. The marker can be read without
  submissions. It takes an account that lost its Submission capability between
  the send and the edit, and a draft that could not be retired.

- **Graph `draft_discard` on a native handle can stop a queued send.**
  Exchange keeps a scheduled message as a draft under the same id. A lookup
  handle to a queued message is refused because a DELETE would stop the send
  (`reference/graph/mail-writes.md` "Partial commitment of sends"), while a
  native handle, such as the retry handle after an uncertain `/send` or the
  handle a caller held before scheduling, is deleted without a check
  (`admit_draft` in `crates/graph/src/account/pim/drafts.rs`). Deleting a
  scheduled message in Drafts is also how an Outlook user stops it, so settle
  whether the native door should refuse like the lookup door or is right as it
  is, and say why at `admit_draft`. A check costs up to two reads per discard.
  The Exchange behaviour is not verified live.

- **Stale citation in the CardDAV reference.** `reference/carddav.md` "Contact
  doors" names `partition_hydrated_vcards` as what sends an unreadable card to
  `failed_ids`. That function is test-only; the listing goes through dav-core's
  `hydrated_page`.

- **Some tests outside bifrost-net read the host trust store.**
  The priority and reopen tests in `crates/graph/src/client/tests.rs` and
  `default_dav_rides_the_shared_net_on_the_shared_registry`
  (`crates/imap/src/account/factory.rs`) use `Net::shared_default`. On a host
  with an unreadable `SSL_CERT_FILE` or no CA bundle the shared constructor
  retries on each call, so the Graph tests cannot rely on getting one `Net`.
- **DAV text search trusts that the server's `text-match` is a substring
  test.** The text legs now send `server_text_needle`'s inert run
  (`crates/dav-core/src/query.rs`), which is complete against any server
  doing RFC 5051 `i;unicode-casemap` substring matching on the value it
  hydrates. A server whose matcher is whole-value equality still drops
  candidates silently. Zimbra's `TextMatch` was once read that way from its
  published code, unverified against a live server. If confirmed, the only
  client-side answer is listing plus local match for that server, chosen by
  a probe or a quirk flag.
- **Graph range reads can miss an all-day row from a far-off calendar
  zone.** `EventRange` now carries a required viewer zone, and Graph's
  `calendarView` and the EWS public `CalendarView` receive the viewer's timed
  window only (`graph_range_window`). If Graph selects all-day items by the
  calendar's own midnights, as Google documents for itself, a June 2 all-day
  item on a calendar more than a day's offset from the viewer falls outside
  the viewer's June 2 query (unverified for Graph). bifrost-google closes the
  same gap with a covering query (`google_range_cover`) plus label pruning;
  Graph cannot copy it yet because `event_from_graph` takes an all-day row's
  dates from the UTC clock it requests (`converted(true)` of the returned
  clock, `originalEndTimeZone` not selected), so its labels cannot back the
  pruning, and EWS splits windows and caps requests before hydration, so a
  blind 28-hour widening can turn a short query into a limit error. Needs
  Graph's all-day selection semantics established, authoritative all-day
  labels on the REST projection, then the cover.

## Coverage gaps from the October 2026 hunt

Not findings; areas the hunt did not reach in depth, for the next pass.

- Docs: the pass before 0.2.0 covered the README and the process docs only. The
  other `reference/` pages were not reviewed.
- Graph: public-folder EWS, autodiscover, cloud upload and search.
- Sync: `cursor/coverage.rs`, `cursor/ledger.rs`, `cursor/ledger_envelope.rs`,
  `backfill/*`, `engine/lane.rs` and `repair.rs`, the largest files.
