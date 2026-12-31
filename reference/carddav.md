# bifrost-carddav reference

`bifrost-carddav` is the standalone CardDAV contact account: a factory that
discovers a principal's address books and directory gateways, and an
`Account` impl exposing the shared contact primitives, bounded directory
search, and cursor-based sync of each address book. It sits on
`bifrost-dav-core`, which owns the dispatcher, credentials, the 207 reader,
write outcomes and the collection kernel; read [dav-core.md](dav-core.md) for
those. It borrows `bifrost-mime`'s strict RFC 2045 media type parser for photo
media type parameters. This page covers what is CardDAV's own.

## Public surface

The published items:

- `CardDavCredentials`: `bifrost_net`'s `HttpCredentials`; see
  [dav-core/dispatch.md](dav-core/dispatch.md#credentials).
- `CardDavConfig`: base URL plus credentials (`Debug` and `Clone`, no
  equality). `Debug` renders only the origin.
- `CardDavAccountFactory`: implements `AccountFactory`.

The raw DAV client and parsers are crate-private. The IMAP account composes a
CardDAV leg with `ImapAccountConfig::with_carddav(CardDavConfig)`, handing it
its own `AccountNet`. JMAP, Google People and Graph expose their own contact
primitives; calendars are `bifrost-caldav`.

## Module layout

The crate's modules:

- `lib.rs`: config, credentials, factory.
- `account.rs`: the contact-only `Account` impl.
- `client.rs`: `CardDavClient`, a newtype over `DavDispatch` with CardDAV
  bodies, and the directory guard it installs.
- `parse.rs`: the `PropSet`s `AddressBookProps` (`<addressbook/>`,
  `<directory/>`, privilege markers, `displayname`, `getctag`) and
  `ContactProps` (`<collection/>`, `getetag`, `getctag`, `getcontenttype`,
  `address-data`). `CardDavFailedResource` and `MultigetOutcome` alias the
  shared types. An `<addressbook/>` counts only inside `<resourcetype>`, as
  CalDAV's `<calendar/>` does, so one named inside `<D:owner>` or an extension
  cannot mint a phantom book.
- `vcard.rs`: vCard projection and writers; `vcard/name.rs` holds what a
  rename does to N, and `vcard/entries.rs` how edited EMAIL, TEL and ADR lists
  go onto their lines.
- `dialect.rs`: the `Dialect` binding (`CDAVCTAG1` cursor magic).
- `capabilities.rs`: contact-only `AccountCapabilities`.

## Opening an account

`CardDavAccountFactory::open(account_id)` runs the shared principal walk
([dav-core/dispatch.md](dav-core/dispatch.md#principal-discovery)), then
`discover_addressbook_home` reads `addressbook-home-set` and
`directory-gateway` from the principal. A principal naming no home is
`Protocol(MissingField)`. `OpenedAccount::skipped_scopes` follows the shared
rules ([dav-core/collection.md](dav-core/collection.md#sync-scopes-and-cursors))
and also names a selected home that is an admitted directory, whose personal
enumeration is skipped. `open` delegates to `open_with_client`, so
the whole path runs against a scripted transport.

### Address books

`address_books_list` is a depth-1 PROPFIND on the home, keeping
`resourcetype` entries containing `addressbook`. The PROPFIND asks for
`current-user-privilege-set`, and `can_create_contacts`, `can_update_contacts`
and `can_delete_contacts` derive from it. An empty set or a set without a
write privilege means read-only. An unanswered property leaves the book
writable by assumption. Privileges in other properties don't count.

A home with no address books yields an empty list. The depth-1 answer
includes the home itself, so a home that doubles as a book already appears
in the list.

Only the book selected at open gets `is_default`, even if a later listing
changes order. If that book disappears, no other book gets the flag. Users
expect a save without a book id to go to the displayed default.

The default address book is `Option<String>`, `None` for an empty home, for
the reasons [caldav/account.md](caldav/account.md#calendars) gives: a call
naming no book then fails locally with `Request(Malformed)`. Only
`contacts_list`, `contact_create` and `contact_search` reach the default;
`contact_get` and `contact_update` derive the collection from the resource
URL. Books and cards carry `ContactCorpus::Main`; CardDAV has no
auto-collected corpus.

## Directory guard

Directory gateways come from draft-daboo-carddav-directory-gateway-02, not
RFC 6352: `CARDDAV:directory-gateway` on the principal and the
`CARDDAV:directory` resourcetype marker. The plural href extractor reads every
successful gateway value against the effective response URL, with no
context-root fallback. Discovery returns home plus gateway URLs without
changing trust; admission happens after authenticated discovery
([dav-core/dispatch.md](dav-core/dispatch.md#credential-origin-admission)),
and HTTPS accounts refuse HTTP gateways. Only the principal's home-set and
gateway properties extend the origin set: a directory marker in a home listing
is searchable only when its origin is already trusted. Refused gateways do not
enable `directory_search`. Admitted URLs are sorted and deduplicated by DAV
URL identity.

Gateways are read-only lookup scopes, never personal books, defaults or sync
scopes. The refusal set is monotone: every advertised gateway and marked
directory at open (remembered even when admission refused it), plus every
directory marker a later home listing shows. Markers add exclusions and never
remove one until reopen, even if a later listing omits them. Tightening
personal access is safe live; widening credential trust or the searchable
surface needs authenticated rediscovery on reopen. Origin trust, search
gateways, capabilities, defaults and candidate sync scopes are open-time
snapshots, and scope discovery omits candidates that later join the set.
Principal-advertised exclusions are seeded before the first home listing, so
an admitted home inside a directory is not enumerated: it gives no personal
book or default, while directory lookup stays available.

Membership compares resolved URL ancestors by DAV identity (same origin,
whole path segments), ignoring queries, so a similarly prefixed sibling stays
writable. Two layers enforce it:

- **Preflight**: create destinations, update sources (before the GET),
  relocation destinations, delete targets, and personal `contacts_list`,
  `contact_get` and `contact_search` inside a directory return classified
  `Unsupported` before any request, cached and default ids included.
- **Per-hop guard**: the `DavRequestGuard` CardDAV installs at construction
  refuses every method and operation targeting a known directory, request URL
  or rebased `Destination`, redirected hops included. The one exemption is a
  `DirectorySearch` REPORT (typed method) whose target is exactly a gateway
  admitted at open; a GET, a gateway descendant or a later-observed directory
  is not exempt. New operations are protected without a list entry. Cloned
  clients share the live set, so a marker seen in one stream tightens every
  view.

A refusal has an `Unsupported` cause with `ErrorScope::DirectoryGateway { url }`.
A refused later hop is never sent and keeps `Acknowledged` evidence for the
answered redirect. If the write is unreplayable and an earlier redirect may
have followed a committed request, the error is `Protocol(PartialResponse)`
requiring reconciliation, with the refusal in its cause chain; replayable
requests keep `Unsupported`.

At establishment, inventory and changes, the kernel translates a directory
refusal into `SyncState(ScopeRevoked)` with the original cursor scope and
operation, deriving `Engine(DisableScope(scope))`: retrying or a different
strategy cannot make directory enumeration personal sync, and quarantining the
scope stops the walk without restarting the account. Inventory emits only
`Terminated`; changes emit no changes or checkpoint. Redirect evidence
survives, and a redirected directory URL never replaces the retired scope.
The snapshot preflights its collection before any request, and the per-hop
guard catches a directory learned from that very response before member
enumeration. A seeded snapshot rechecks the guard before answering `Ready`,
because the seed was read earlier and a marker seen since must still refuse
the book.

## Directory search

`directory_search` is enabled only with an admitted gateway; a false
capability returns `Unsupported` before cursor validation or I/O.
`directory_enumerate` is false, so an empty or whitespace query is
`Unsupported`. A supplied cursor is a local `Request(Malformed)`: the endpoint
has no paging. An omitted limit is 250; zero returns an empty complete page
locally. A capability with no admitted gateway returns
`Internal(InvariantViolated)`; opened accounts never build that state.

A query issues one depth-1 `addressbook-query` REPORT per gateway (RFC 6352
for the query, text-match and truncation): it asks for `address-data`, an
`anyof` filter over FN, EMAIL, N and NICKNAME with `i;unicode-casemap` and
`contains`, and `C:limit/C:nresults` set to the caller's limit. Filter
refusals (400, 405, 501, or 403 naming a filter precondition) return
`Unsupported`; other refusals classify normally. There is no
enumerate-and-match fallback and no local match.

A response-level 507 for the request URI inside the 207 (the shared
`ResponseParts::is_result_limit_marker` reading) is consumed before
per-resource classification, with or without
`DAV:number-of-matches-within-limits`: rows survive and `Page::truncated` is
true, never `QuotaExhausted`. A resource-level 507 classifies normally. Local
overflow past the global limit also sets `truncated`. Every result has
`next_cursor: None` and `estimated_total: None`; terminal does not imply
exhaustive. Unparseable cards, missing data and refused resources go to
`failed_ids`; email-less cards are skipped.

Results project to `DirectoryCard` with provider CardDav:

- **Email**: the preferred non-empty email is the key (lowest valid v4 PREF,
  or the v3 preferred flag, provider order breaking ties); other emails and
  phones stay in provider order.
- **Title**: the first non-empty TITLE in wire order.
- **Company and department**: the first structured ORG component, and the
  later non-empty components joined with `; `. Escaped semicolons stay inside
  their component.

Gateways fan out with at most four REPORTs in flight. Merge order is lexical
gateway URL, then response order, first wins; dedupe uses only the primary
email, trimmed and Unicode-lowercased. The limit is global. A failed gateway
is a `SkippedScope` naming `ErrorScope::DirectoryGateway { url }` while the
others stay usable (an empty success counts); if all fail, the worst recovery
error is returned.

## Contact doors

- **`contacts_list`**: a depth-1 PROPFIND of the book, paged by the shared
  watermark ([dav-core/collection.md](dav-core/collection.md#paging)), then
  `addressbook-multiget` (`Depth: 0`) of the page, re-sorted by `native_id`
  since a multiget answers in any order. `Account::contacts_list` takes no
  limit, so `CONTACT_PAGE_SIZE` (250) is fixed here; a caller-chosen size would
  be a signature change in `bifrost-types`. A card that will not parse goes to
  `failed_ids` (`partition_hydrated_vcards`).
- **`contact_get`**: a plain GET of the contact URL, the validator read from
  the `ETag` header and normalized as a multiget `getetag` would be. A
  multiget against a derived parent breaks on nested collections and split
  principal namespaces, and some servers reject absolute-URI hrefs in a
  multiget body. A missing resource is `NotFound(Contact)` built by
  `not_found_error`, which decorates the classified 404 with the contact
  scope, so its byte-count evidence and acknowledged attempt survive. An
  unparseable card is `parse_error` (`Protocol(ParseFailed)`, acknowledged),
  the server's fault. `contact_update` reads through the same path.
- **`contact_create`**: a vCard 4.0 PUT with `If-None-Match` to a UUID-backed
  `.vcf` path. The UID is the bare UUID; existing UIDs, including ones ending
  in `.vcf`, are kept verbatim on updates and moves so other clients keep the
  contact's identity, and no UID migration runs.
- **`contact_create_preflight`**: the create's pre-I/O preparation
  (`prepare_create`: book resolution, the directory refusal, field
  violations, then the encoder) with no request; it mints a UUID and discards
  it, so the later create uses its own identity. Dispatcher admission runs
  only when a request is sent, so a passing preview can still be refused.
- **`contact_update`**: fetches, applies `ContactPatch` and PUTs under the
  shared precondition rules
  ([dav-core/writes.md](dav-core/writes.md#validators-and-preconditions)).
  Every field is compared with what the card shows, so a form that sends the
  whole contact back edits only what the user changed. An update that changes
  nothing sends no PUT, and beside a move it is a move-only patch. A caller
  version is then answered by the strong tag of the GET: another tag is
  `ConcurrencyConflict`, and a weak or missing one, which RFC 6352 section
  6.3.2.3 doesn't allow, is `Unsupported`.
  Capabilities advertise `MutationConcurrency::ExpectedVersion` for it and
  `contact_delete_if_version`. Another address book relocates through
  [dav-core/writes.md "Relocation"](dav-core/writes.md#relocation); since the
  contact id is the resource URL, a move gives a new id, returned in
  `ContactUpdated`. An in-place update returns the id passed; a later sync may
  spell the href differently.
- **`contact_delete`**: the shared DELETE rule
  ([dav-core/writes.md](dav-core/writes.md#delete)), with no validator.

### Contact search

Non-empty `contact_search` and `contact_autocomplete` run eight
`addressbook-query` REPORTs asking for `QUERY_HREF_PROPS` (no
`address-data`), under the shared filtered-query rules
([dav-core/collection.md](dav-core/collection.md#filtered-queries-and-the-degrade)).
The query uses `Depth: 1`. `contact_matches` over the hydrated page is the
authority, through `hydrated_contacts_page`: it reads projected fields and
folds case with Unicode lowercasing, where `i;unicode-casemap` sees raw vCard
properties. So FN, EMAIL, ORG, TITLE and NOTE are text-matched against the
query's inert run, N against its run without spaces (a display name from N is
its components re-ordered and space-joined, so "john doe" matches
`N:Doe;John`), and a query with no inert run lists the book. TEL and ADR are
presence tests: the multiget asks for the default vCard 3.0, and a server
storing vCard 4.0 may convert their spelling on the way out (a `tel:` URI
losing its separators, an RFC 9554 structured street re-ordered), so the
local match can accept a spelling the server never matched. An Outlook user
searching for a number or street expects the contact who has it. The price
is that every card with a phone or address is a candidate, so pages can be
sparse or empty before a match. A result limit, at the top level or inside
the 207, degrades like a refused filter, as does a failed leg the listing
may answer for; any other leg failure fails the search
([dav-core/collection.md](dav-core/collection.md#filtered-queries-and-the-degrade)).
`estimated_total` is the candidate
count. The degrade lane, and an empty query, is the depth-1 listing
`contacts_list` takes. The href is also the `native_id`, so a mid-walk
degrade neither re-serves nor skips. The walk criteria are the operation and
book for `contacts_list`, and the prefilter's shape (`CONTACT_SEARCH_PLAN`),
the book and the query for search; a new prefilter shape restarts old
cursors. `contact_autocomplete` enumerates the candidates once and hydrates
batches until it holds `limit` local matches or the candidates run out,
rather than returning the first page, which the presence legs can leave
empty. A zero limit is answered after the cursor checks and before any
request, with no `estimated_total` and no discovery failures. This searches
the personal corpus only; directories are searched only by
`directory_search`.

### Unsupported doors

Mail, filter, blob, push subscription, calendar and settings methods return
`Unsupported` stamped `Protocol::CardDav`. A versioned relocation carries
`UnsupportedReason::ConditionalRelocation` within `Unsupported(ContactUpdate)`.

## vCard projection

Reader and writer share `logical_line_groups` for RFC 6350 unfolding (exactly
one leading WSP), so an edit removes exactly the lines a read took a value
from. `split_content_line` then handles quoted parameter values with `:`, `;`
and `,` and keeps every TYPE value. A vCard 2.1 parameter value without its name (`EMAIL;WORK:`)
is accepted on every version. `7BIT`, `8BIT`, `QUOTED-PRINTABLE` and `BASE64`
read as ENCODING, `INLINE`, `URL`, `CONTENT-ID` and `CID` as VALUE, and any
other word as TYPE. An explicit `TYPE=` is always a label. A malformed content
line such as an unterminated parameter quote or missing value delimiter is a
`VCardParseError`: on `failed_ids` in bulk lanes, `parse_error` on single
reads. A present-but-empty value is indistinguishable
from absent.

The display name is the last FN with text, else the last N that has some in its
first five components. A name of only spaces is no name, on a read as on a
write. A form sends back the name it was shown, so a blank line that hid a
stored name would clear it on the next save.

For legacy imports, personal and directory text projection honors
`ENCODING=QUOTED-PRINTABLE`, or the bare `QUOTED-PRINTABLE` (vCard 2.1
sections 2.1.3 and 2.1.5). The reader
joins soft-wrapped lines before decoding, and splits structured values at
wire separators so an encoded semicolon stays inside its component. Decoded
bytes read as UTF-8 or as Latin-1 for `CHARSET=ISO-8859-1`, and encoded line
breaks read as LF. On a 2.1 card an encoded backslash (`=5C`) is a literal
backslash, since 2.1 escapes nothing in text but the semicolon of a structured
value; on later versions it may start an escape the producer wrote before
encoding. An unencoded backslash reads as an escape on every version, because
importers write such escapes on 2.1 cards too. Invalid hex escapes stay literal, and a value whose decoded bytes cannot be read keeps
its wire text so the rest of the imported contact stays available.

The writer splices: preserved lines are re-emitted byte for byte on their
physical line groups, and only new lines are encoded and wrapped, by
`LineWriter`. On 3.0 and 4.0 they are folded (the 75-octet budget reserves the
continuation space). A quoted-printable soft continuation
belongs to the same group, so replacing its field also removes that
continuation. The card's closing `END:VCARD` is never a continuation, so
editing a note cut off after its soft break keeps the end of the card. New
lines go in ahead of such a note, which would otherwise absorb them on the
next read. The VERSION line picks the emitted forms, and a card with no
VERSION line is written as 4.0:

| Field | vCard 4.0 | vCard 3.0 | vCard 2.1 |
|---|---|---|---|
| Preferred | `PREF=1` | `TYPE=PREF` | `TYPE=PREF` |
| Inline photo | `PHOTO:data:<type>;base64,...` | `PHOTO;ENCODING=b;TYPE=...`, or `PHOTO;VALUE=URI:data:...` for a non-image or parameterised type | `PHOTO;ENCODING=BASE64` whatever the media type, which goes in `TYPE=` or `X-BIFROST-TYPE=` |
| Photo link | `PHOTO;VALUE=URI:` | `PHOTO;VALUE=URI:` | `PHOTO;VALUE=URL:` |
| Text | backslash escapes, folded | backslash escapes, folded | plain, or quoted-printable |

### The card of an assistant

vCard 2.1 writes an assistant as `AGENT:` followed by a whole card, on the same
line or the next. Those lines belong to somebody else: a user does not expect
the assistant's phone in the contact, nor to lose it by editing the contact's
own. So the reader and VERSION detection skip them, an unreadable one does not
hide the contact, and the writer keeps them line for line. The shared model has
no place for an assistant, so they are not shown at all.

- **What opens one**: the value `BEGIN:VCARD`, or an empty AGENT, which claims
  the next `BEGIN:VCARD` line. Lines between the two are the contact's and are
  tolerated, so that no edit can change who owns the lines after them. A
  `BEGIN:VCARD` without an AGENT opens nothing. A 3.0 agent is one escaped
  line, however it is folded, and opens nothing either.
- **Soft breaks**: a cut-off quoted-printable value never takes in the line
  that opens an assistant's card. Inside one, `END:VCARD` after a soft break is
  wrapped text while the lines after it can still end every open card, and the
  end of the card otherwise. Two cards still read wrong, because their lines
  allow either reading. Wrapped text that is exactly the opening of an
  assistant's card is taken for one, since the other choice would hand an
  assistant's data to the contact. A cut-off value inside the assistant's card
  loses the end of that card when a later value holds `END:VCARD` as wrapped
  text.
- **An assistant's card that never ends** takes in every line after it. New
  lines go ahead of its AGENT when the contact has no END of its own.

### Writing a vCard 2.1 card

A user whose old card is edited expects the new values to look right in the
client that wrote it, so the new lines follow 2.1 and the card is not
upgraded: an upgrade would have to translate properties the user never
touched. The forms follow the 2.1 specification, except that a label or photo
format it does not list is still written; they are unverified against another
client.

- **Text** is plain when it is printable ASCII, fits the line, has no
  backslash or edge space, and no structured component holds a semicolon.
  Anything else is `ENCODING=QUOTED-PRINTABLE`, with `CHARSET=UTF-8` when it is
  not ASCII, line breaks as `=0D=0A`, and each component encoded between bare
  semicolons.
- **Wrapping** never uses an ordinary fold in text, a link or a property head,
  because 2.1 unfolding keeps the leading space. Quoted-printable text wraps
  with soft breaks after the head; a base64 payload goes on indented lines
  closed by a blank line; a link or a long head stays on one line.
- **Labels** of ASCII letters, digits, `-`, `_` and `+` go out as `TYPE=`,
  listed by 2.1 or not. 2.1 has no quoted parameter value, so any other label,
  and a photo media type that is neither a bare hint nor a plain
  `image/<subtype>` of those characters, goes out percent-encoded in
  `X-BIFROST-TYPE=`. The reader takes that parameter as a TYPE on every
  version and ignores a malformed one. Other clients see the value without the
  label.
- **FN** is not synthesized for a 2.1 card that has none, since 2.1 does not
  require it.

### Field rules

- **EMAIL, TEL and ADR edits** follow the shared rule
  ([types/contact.md "Editing a list"](types/contact.md#editing-a-list)), in
  `vcard/entries.rs`. A changed list is written ahead of END in the submitted
  order. A line whose row says the same is written byte for byte. An edited one
  keeps its group and its parameters, with these exceptions:
  - A new label replaces every TYPE.
  - `VALUE` and `MEDIATYPE` go when a URI becomes plain text. A URI is written
    without TEXT escapes.
  - `LABEL` and `GEO` go with any change of an address, `TZ` with its locality,
    region or country, and `CC` with its country.
  - A line that was quoted-printable is encoded again.
- **Groups**: `item1.EMAIL` with `item1.X-ABLabel` is how Apple's clients label
  a value. The prefix stays on its own entry. The `X-ABLabel` line goes when
  the user sets another label, because those clients show it in place of TYPE,
  and `X-ABADR` goes when the country changes. Both go with the last line of
  their group, whichever properties the group held. If a relabelled entry shares its group, it leaves the group, and
  so does an address whose new country the code doesn't fit while it still fits
  another address there.
- **Preference**: the lowest valid v4 ordinal within each EMAIL, TEL or ADR
  group is the shared primary flag; ordinary labels use TYPE. A `DERIVED` line
  can't be changed, so an edit whose preference it contradicts is refused.
- **ADR**: maps to `ContactAddress`; po-box and extended components lead the
  ordered `street` vector. An edited address keeps each line in its component.
  If the lines no longer follow that order they all go into the street
  component, as on a new address. The detailed components of RFC 9554
  (section 2.1) aren't read. A new street removes them, because a reader that
  prefers them would not show it. A new locality removes the district and
  subdistrict. Separately supplied
  formatted postal text has no mapping and is refused before I/O with indexed
  `FormattedUnsupported` violations. A label made only of empty TYPE values,
  or containing the reserved `PREF`, is refused with `LabelUnsupported`. Both
  are `UnsupportedReason::DataRepresentation`, so a user can correct the
  fields without losing address text or changing the preferred entry.
- **ORG and TITLE** (`vcard/jobs.rs`): each group is read by itself, and
  lines without one count as a group. Its only ORG and its only non-empty TITLE
  are one organization in either order, listed where the ORG stands. In any
  other group an ORG takes the first non-empty TITLE between it and the next
  ORG. Other non-empty titles become rows with empty companies, so each job title
  survives an edit. The exception is an ORG without any text: it shows nothing
  and takes no title, but counts as an ORG, since a client can write one for a
  job without a company.
  - **Edits** follow the shared list rule, with an id made from both lines. A
    changed list is written ahead of END, or of a last line that is cut off, in
    the submitted order. Read-only rows stay where they are. Each of the two
    lines is written on its own: one whose text is unchanged is written byte
    for byte unless its group changes or it is cut off, and a changed one keeps
    its group and
    the parameters that still fit. `SORT-AS` spells the old name and goes, and
    so do `ENCODING` and `CHARSET`, and on a TITLE that was a URI and is no
    longer one `VALUE` and `MEDIATYPE`. A
    line the row gains takes the group only.
  - **A title that would join an organization it doesn't belong to**, or part a
    read-only row, changes its group: a grouped one loses it, or, where that
    doesn't help or it has none, it gets `standalone`, or `standalone2` and so
    on when that name is taken.
  - **Components** follow the
    [shared organization fields](types/contact.md#companies-and-units).
    The first ORG component is the company. Every later component is a unit.
    An empty one ahead of a unit counts, since it says which level that unit
    is. Empty ones at the end don't: Apple's clients write `ORG:Acme;` for a
    company alone. Clearing the company keeps a leading separator
    so a department stays a department. The writer escapes literal semicolons
    even in a company alone. Unchanged components keep their wire spelling
    where the encoding permits.
  - **`DERIVED`** on either line makes the row read-only. A company that would
    join the title of such a row, or part its two lines, moves with its own
    title to a group no other job has. A label on the old group stays behind.
    An edit that would make the lines of two such rows read as one job is
    refused, also where moving another of the user's jobs between them could
    prevent it: that could take a job the user did not touch off its label.
- **Entry ids** of lists and notes come from the full resource URL, the
  unfolded line and its occurrence among identical lines. Two books can both
  contain `1.vcf`, and clearing a note in one must leave the other alone. The
  URL counts by its DAV identity, so another spelling of the href gives the
  same ids. Read the contact again after moving it. A server can spell a line
  one way in a listing and another in the GET an update makes. So a list whose
  rows all show what the card shows, and whose ids name either those entries
  or nothing, is unchanged, and a repeated update writes nothing more.
- **NOTE** uses the last non-empty line for display.
  [Editing the shown note](types/contact.md#editing-the-shown-note) changes
  only that line, even if another now follows it. A correction keeps the
  group and applicable parameters. When the target is missing, a correction
  writes nothing if the contact already shows the requested text, since the
  user asked for no more. That is how a repeated save finds its own work. It
  conflicts otherwise, also when a note that isn't shown has that text. So a
  repeat conflicts when another client added a later note in between. Nothing
  in the card marks the correction, because an Outlook user expects no private
  bookkeeping in a contact that other clients read. A new identical copy of the
  original makes the target ambiguous, so a change conflicts. A correction
  also conflicts if a later note ends in an unfinished soft break and would
  hide the correction. You can still clear the named note or edit the later
  one. Line breaks compare as LF.
  Empty text clears a named note. A `DERIVED` note has a read-only id.
  Clearing it fails. A change adds a separate note after it, unless a
  cut-off line prevents that, in which case the write fails. Its id still
  resolves afterwards, so a repeat looks at the notes after it. If the last one
  has the text it writes nothing, and if an earlier one has it the repeat
  conflicts rather than add a second copy. If another client rewrote or removed
  the added note, the repeat adds it again.
- **N**: the create path writes the whole display name as the family part
  (N is mandatory in 3.0). A display name can be a company, a department or a
  person in any name order, so it is never split into guessed parts.
- **Renaming**: a `display_name` patch rewrites FN and keeps N in step, so a
  client that shows or sorts by N does not keep the old name. Which components
  change is the shared rule
  ([types/contact.md "Renaming a contact"](types/contact.md#renaming-a-contact)),
  with these additions:
  - A blank name clears every component. If no name line holds any text
    or `SORT-AS`, it changes nothing.
  - The name the card already shows leaves every name line, translations
    included. CRLF and CR from a form compare as LF.
  - Where several N lines hold text, the one shown is the one corrected.
  - An empty, blank or missing N stays when the card had a display name, because
    company cards leave it empty on purpose.
  - A name written undivided goes into the family component, as on create.

  A rewritten N replaces every N line and has no parameters. The old name's
  sort keys go on every rename: SORT-STRING, and SORT-AS, which makes an N that
  would stay be written again with the same parts. Kept parts retain their wire text on 3.0 and
  4.0, so a list of names stays a list; where that text cannot be written
  again, and on 2.1, they are re-encoded without the controls TEXT cannot
  carry.
- **PHOTO**: both inline forms are read; the last decodable value wins and
  malformed ones are ignored. A `photo` patch replaces or clears the inline
  form, a `photo_url` patch the URI form; the value the card shows changes
  nothing, and untouched PHOTO lines keep their parameters and folding. Reads report `ContactPhotoState`: `Absent` when no
  PHOTO holds inline data (a URI-only PHOTO is `photo_url`), `Present` for the
  last decodable one, `Unavailable` when a PHOTO was neither a URL nor
  decodable and none was. The two lanes are external URI and inline bytes, and
  both can be URI-valued lines: a `data:` URI is inline. A line is classified
  in this order: a `data:` value is inline; a line carrying both `VALUE=URI`
  and a binary marker (`ENCODING=b`/`BASE64`, `VALUE=BINARY`, in any value
  position) contradicts itself, so the value decides: one with a colon, which
  base64 cannot hold, is a URL and any other is inline; `VALUE=URI` alone
  makes the value a URL; any value that reads as a URI (a scheme of two or
  more characters, something after the colon, no whitespace or control) is a
  URL on every version, even with a binary marker; any other `http://` or
  `https://` value is a URL only without a binary marker. vCard 2.1's
  `VALUE=URL` means the same as `VALUE=URI`. RFC 6350 makes PHOTO
  URI-valued by default, and a colon cannot occur in 3.0 base64, so a bare
  `PHOTO:ftp://...` shows as the link it is rather than a photo that failed
  to load. Schemes match ASCII case-insensitively, on the same
  TEXT-unescaped value for projection and for deciding which patch replaces a
  line, so a malformed `DATA:` line belongs to the inline lane. A value that
  reaches the end of this classification is opaque, even if it looks like
  base64. It can report `Unavailable`. An inline clear or replacement removes
  it because a user changing the picture expects the old PHOTO line to go
  away even when the client cannot read it. A URL patch preserves it. An empty
  `VALUE=URI` line is in the URL lane but reads as nothing: it neither hides
  an earlier URL nor makes the inline photo `Unavailable`, and a URL clear
  removes it. An empty binary payload does not replace an earlier photo, and a
  `photo` patch with no bytes is refused (`Some(None)` is the clear). A
  `photo_url` is written only if it rereads unchanged: a `data:` URI is
  refused, since it would land in the inline lane, and so are an empty value
  (it reads as no photo; `Some(None)` is the clear) and any backslash (not a
  URI character, and the reader undoes TEXT escapes).
- **Reading a `data:` URI** (RFC 2397): the metadata ends at the first literal
  comma; one final bare `base64` component is the marker, and only with it is
  the percent-decoded payload base64-decoded. Each metadata component is
  percent-decoded once, after the `;` split, so an encoded `;` or `=` stays in
  its value. Parameters with no essence mean `text/plain`; no metadata at all
  means no media type. On a 3.0 binary PHOTO a `MEDIATYPE` that is a writable
  full type wins over the `TYPE` hint. A media type is reported only when the
  writer would accept it, so every one a read returns can be written back;
  unusable metadata leaves the bytes with no media type.
- **Photo media type** on write: a bare hint (`PNG`) or a plain
  `image/<subtype>` goes out on 3.0 as the `TYPE` hint, the two being
  equivalent. Any other `type/subtype` goes out on 3.0 as a `data:` URI,
  because a reader expands a bare hint to `image/<hint>` and
  `application/octet-stream` would come back relabeled; a user re-saving a
  photo expects the server to keep the type it served. A type with parameters
  goes out as a `data:` URI on 3.0 and 4.0, each parameter name and decoded
  value percent-encoded on its own. Refused on every version: an essence
  character outside the RFC 6838 restricted-name set that is literal in a URI
  (`#`, `%`), parameters on a bare hint, parameters strict RFC 2045 rejects
  (non-ASCII, a trailing `;`, no `=`, a duplicate), RFC 2231 `*` names, and
  empty values, which RFC 2397 cannot spell. A refused type that strict RFC
  2045 still parses (a `*` name, an empty value, a tab before a parameter, a
  restricted-name essence character) is the destination's limit, not the
  caller's mistake: the update refuses it before the GET as `Unsupported`
  (`DataRepresentation`) with a `Photo` / `MediaTypeUnsupported` violation,
  alongside any other unstorable fields. A type the parser rejects, or a
  bare hint that is not a token, stays `Request(Malformed)`.

Value encoding follows the shared content-line rules
([dav-core/multistatus.md](dav-core/multistatus.md#content-lines)): TEXT (FN,
N, UID, EMAIL, TEL, ORG, TITLE, ADR components, NOTE) through `text_value`,
TYPE parameters through `param_value`. 2.1 refuses the same characters and
encodes as above. URI values have no escape form: the
PHOTO URI goes out verbatim through `uri_value` (a comma or semicolon stays
bare, as RFC 6350 requires) and refuses every ASCII control, line breaks
included; the inline photo media type is validated as above instead. The
reader still unescapes a PHOTO URI, which is lossless because a valid URI has a backslash only percent-encoded.
`vcard_from_create` and `vcard_from_patch` return a `VCardWriteError` naming
the field. `write_error` maps `NOTE_GONE` to `ConcurrencyConflict` and other
errors to `Request(Malformed)`. Before the GET, `check_patch` runs the patch
writers against no card for every version. Encoder refusals are independent
of the card's version, group prefixes and N. Note conflicts and refusals
about `DERIVED` lines depend on the fetched card. For a 3.0 or 4.0
card without FN, the writer builds FN from the server's N. It drops controls
that TEXT cannot carry and keeps N verbatim. An update that changes nothing
adds no FN.

## Address book sync

Each discovered book is one `CursorScope::FolderType` with `ObjectType::Contact`
([dav-core/collection.md](dav-core/collection.md#sync-scopes-and-cursors)).
`discover_topology` reports one namespace in the `carddav` family, key
`configured`, under the shared completeness rules
([dav-core/collection.md](dav-core/collection.md#sync-scopes-and-cursors));
an advertised directory used as the home is also incomplete, because personal
enumeration is skipped.

`establish_initial_cursor` builds a hybrid cursor from the book URL, the
confirmed collection `getctag` when available, and a sorted href and etag snapshot.
`contact_snapshot` takes a `CtagSource`: `Collection` reads the selected
collection at depth 0, asking for `getctag` and `resourcetype` so a directory
marker reaches the guard before the listing is sent, and `Known` spends no
request. Establishment and inventory use `Collection`, so the request scales
with one book, not the home. Overlapping establishments use the shared seeds.

`changes_stream` first runs a ctag short-circuit: a depth-0 `getctag`
PROPFIND (`collection_ctag`), issued whether or not the prior cursor had a
ctag. A match emits an empty batch and keeps the cursor. Otherwise the poll
passes the probe result as `CtagSource::Known` and compares hrefs and etags
under the [shared observation rules](dav-core/collection.md#observation-decisions).
CardDAV has no `sync-collection` lane.

When the probe returns a ctag, the depth-1 listing also requests `getctag`.
Only a matching value on the book itself confirms the tag. A missing or
different value leaves the complete snapshot without a ctag. This keeps a
changed-book poll at two round trips and prevents a later matching probe
from hiding the deletion of a contact first seen after the earlier probe.

A live poll certifies a checkpoint-bearing `CaughtUp` after a fresh matching
ctag or a complete listing and diff; refusals and empty listings the diff
treats as unobserved yield no frontier. A rebaseline's replacement cursor
starts without a ctag, so its first poll compares hrefs even if the tag
matches the one sampled before the repair listing.
