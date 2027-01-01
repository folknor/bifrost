# Gmail mail operations

This page covers Gmail mail outside the sync walks: the relocation rule,
single-object label writes, labels and settings, sending and drafts, message
hydration and blobs, the bulk mutation pipeline, and flag translation with its
reassertion judge. Search and stored filters are on [search.md](search.md).
Request funnels and the shutdown adapter are on [account.md](account.md).

## Relocation rule

`INBOX`, `SPAM` and `TRASH` are Gmail's mutually exclusive display
containers: Gmail shows a message under whichever of them it has, whatever
else is attached. "Move into destination" therefore lowers to adding the
destination and removing every exclusive container that is not the
destination. `flags::move_placement_patch` is the one implementation, shared by
the bulk driver, the single-object builders and filter move and delete
actions, so a consumer gets the same wire semantics from every entry point.

| Destination | Adds | Removes |
|---|---|---|
| `INBOX` | `INBOX` | `SPAM`, `TRASH` |
| A user label | The label | `INBOX`, `SPAM`, `TRASH` |
| `archive` | Nothing: not a Gmail label id, and Gmail rejects applying it | `INBOX`, `SPAM`, `TRASH` |
| `SPAM` or `TRASH` | It | The other two |

Case-insensitive matches of the system destinations are sent in canonical
spelling; user label ids keep the caller's exact case. An optional `source`,
a user label being filed out of, joins the same `removeLabelIds`. It is
skipped when it is `archive`, equal to the destination, or already implied.
System labels compare case-insensitively and user ids exactly, so moving
between user ids that differ only in case removes the source: an Outlook user
expects filing out of a label to remove that label.

## Single-object label writes

Single-object writes go through `users.messages.modify` or
`users.threads.modify` by `MutationTarget`:

- `add_to_container`, `remove_from_container` and `set_label_membership` add
  or remove labels. Adding to the synthetic Archive is the relocation above;
  removing from Archive is a no-op, since archive is the absence of a display
  container.
- `set_is_read` flips `UNREAD` with inverted polarity.
- `move_thread` is one `threads.modify` carrying the add and every removal
  (exclusive containers plus `source`), so the thread never sits in both
  containers. It reports `MoveThread`.
- `delete_thread` moves to `TRASH`, or calls `users.threads.delete` when the
  caller says the thread is already in Trash. Both report `DeleteThread`.
- `set_starred` routes through `set_label_membership` on `STARRED`;
  `apply_label` and `remove_label` use the default provenance dispatch.

Single-label writes admit a Message or Thread target before accepting an empty
patch, so the refusal order holds if the target vocabulary grows. Errors keep
their message or thread scope and resource. A non-label move scope and an
unknown flag operation are refused with typed markers (`MoveRefusal`, an
operation refusal) as per-target request failures with no wire write;
`LabelPatch.unsupported_flags` holds flag tokens only, so a consumer never
receives refusal text as a partially applied flag.

### Absent targets

`AccountOperation::skips_absent_target` applies only with subject-specific
evidence:

| Request | 404 treatment |
|---|---|
| Label `batchModify`, single message or thread modify | Error: the 404 may name a missing label operand, and singleton bisection can't tell |
| `batchDelete` | No per-id answer, so no subject is known absent |
| Thread `DELETE`, draft `DELETE` | `settle_delete` absorbs `NotFound` of that thread or draft as `Ok(())`, with no committed write recorded |

An Outlook user expects a vanished thread or draft gone from view, but a
missing destination reported as an error.

## Labels and settings

Container CRUD treats Gmail labels as `ContainerKind::Label` with native ids.
`INBOX`, `SENT`, `DRAFT`, `TRASH` and `SPAM` map case-insensitively to their
`FolderRole`, as they do in search and filter container queries; user label
ids keep exact case. Archive is a synthetic label-shaped container with native
id `archive` and `FolderRole::Archive`, round-trippable as a label, but
applying it is the relocation. Create, rename and delete call the label
endpoints. Each dispatched label mutation, including one whose answer is
ambiguous, invalidates the shared vocabulary so later flag translation
refreshes first (see [sync.md](sync.md#label-vocabulary)).

Settings use the Gmail settings endpoints:

- `identities_list` and `identity_update` use `users.settings.sendAs`. Gmail
  stores the signature as HTML: a `signature_text`-only patch is escaped with
  line breaks as `<br>`; an explicit `signature_html` is sent unchanged and
  wins.
- `vacation_get` and `vacation_set` use `users.settings.vacation`.

## Sending and drafts

Composition renders MIME through `bifrost_mime::render_rfc5322`, shared with
IMAP, and sends it base64url. `MailDocument` holds a send or a new
draft and emits `Bcc:` so Gmail learns blind recipients.
Inline attachments are encoded into the MIME tree; pre-uploaded attachment
handles are unsupported.

- **Message-ID**: none is rendered; Gmail mints its own. A caller-chosen
  `SendRequest::message_id` is refused `Unsupported(Send)` before any request
  (`pim_methods.caller_message_id` is false), because whether
  `messages.send` keeps a client-supplied id is unverified, and a journal
  holding an id the delivered message lacks would match nothing.
- **Date**: `send_message` stamps the requested origination instant, or the
  send second, as a UTC `Date`. An explicit `draft_send` instant fetches the
  raw draft and replaces `Date` in the same `drafts.send`, keeping other bytes
  and the thread id. Replacement removes every `Date` field and continuation,
  including obsolete spellings with whitespace before the colon. A DKIM-signed
  draft keeps its header bytes. An unsigned draft needs a real header/body
  separator (`bifrost_mime::split_header_block`), or the send is refused as
  malformed, since the bytes are ambiguous. Without an instant the stored draft
  is sent as is, and Sent shows Gmail's `internalDate`.
- **Recipients**: sends check the resolved document with
  `bifrost_types::compose::validate_send_recipients`; empty To, Cc and Bcc is
  `Request(Malformed)` stamped `Protocol::Gmail`. Raw sends parse recipient
  headers strictly, apply the same check and send the submitted octets.
  Stored-draft sends fetch the draft and validate it strictly before submitting
  the id, without rewriting it. Users expect missing or unrepresentable
  recipients to fail before submission. Gmail has no conditional draft send,
  so an edit between validation and send is possible. Draft saves may have no
  recipients.
- **References**: send, draft create and draft update refuse an entry the
  shared entry rule (`bifrost_types::message_id`, described under the
  renderer in `reference/mime.md`) rejects before any request, as
  `InvalidArgument` field `references`.
- **Outcomes**: a 5xx from `messages.send` or `drafts.send` is an uncertain
  submission, since Gmail may have queued it. A success with an empty message
  id still reports success and provider-filed Sent, with a local
  `SubmissionRef::Correlation` token: users expect an acknowledged send to
  appear sent, and a failure would invite a duplicate. A nonempty id is
  `SubmissionRef::Message`. `save_to_sent` is ignored, since Gmail files Sent
  itself.

Drafts use the Gmail drafts endpoints. A nonempty `DraftEdit::remove_parts` is
`Unsupported` with `RequestShape` before any request; part removal is JMAP's.
`attachments_uploaded` with a handle is `Unsupported(AttachmentUpload)`, also
before any request.

### Editing a draft

`drafts.update` replaces the whole message. An Outlook user who changes the
subject expects the rest of the draft to be as it was, so `draft_update`
(`pim/draft_edit.rs`) reads the draft with `format=raw`, edits those octets and
writes them back with the thread id. It never fetches an attachment.

A patch that changes nothing reads the draft as `minimal`, which proves that it
exists, and writes nothing.

| The patch changes | The stored content |
|---|---|
| Neither body nor files | Kept to the last octet, also when it is damaged |
| Files only | Edited in place by `bifrost_mime::replace_files`: files in both lists, the text and the structure stay. See "Editing a stored message" in `reference/mime.md`, also for when it is written again |
| The body | Written again from the stored sections by `bifrost_mime::replace_body`, which copies the files with their header fields and octets |

- **The list of files**: it replaces the files that the selector lists in the raw
  message. What it doesn't list stays on a files-only edit, such as the pictures
  of an HTML version that a later one replaced. There, kept files also stay in
  their places, and new ones follow, whatever the order of the list. With another
  body, the files take the order of the list.
- **A body edit**: `patched_body` applies the patch to the stored sections.
  - A new value replaces everything hydration showed in that field. The other
    form keeps its content, except that an incomplete plain text goes when new
    HTML arrives.
  - A clear removes that form from every section. Plain text that the HTML form
    shows stays when `body_text` is cleared. After a clear of `body_html`, the
    plain versions that remain can include one hydration did not show.
- **Damage**: text that would be written again has to be readable without a
  guess, or the edit is refused and the draft is untouched. Text that the patch
  replaces in both forms doesn't count, and neither do the bytes of a file, which
  are copied or replaced. So a user can take a broken file out of a draft.
  Damaged framing refuses an edit of the files alone, and one that has to find the
  stored files.
- **Sender**: an explicit From wins, an explicit clear uses the account default,
  and an identity without a From saves its send-as address, so users see the
  delegated sender they chose. Without any of these the stored From stays. A
  draft that names no sender gets the account default.
- **Other fields**: the patched ones are written again, and every other field keeps
  its octets, also an address list that does not parse. `draft_send` still
  refuses such a list. What a save drops, and what a new author does to `Sender`
  and a receipt request, is under "Fields a save drops" in `reference/mime.md`.
  Gmail writes the new `Date` and `Message-ID`.

The PUT is sent once (`ReplayPolicy::Never`). The draft can be open in Gmail and on
the user's phone, and a second PUT would erase what was saved there since the first
one. After a lost answer, or a close during the PUT, the error asks for
reconciliation: read the draft before you save again. A failure or a close while
the draft is being read has written nothing and can be retried.

A stored message that can't be edited is refused with
`Unsupported(DataRepresentation)`. A response without the raw message, or with
invalid base64url, is a `Protocol` error.

## Acknowledged creates without an id

Every Google create door applies `account::created`: Gmail drafts, labels and
filters, Calendar events and People contacts. A successful answer with no
usable id is `Created` with a `CreatedWithoutIdentity` warning carrying a
`Protocol(MissingField)` leaf with acknowledged evidence, never a failure.
Gmail draft and label creates decode into `CreateAnswer`, an optional id, so an
answer missing the id or the draft's `message` still reports the save. Only an
answer that is not a JSON object, or whose id is neither a string nor `null`,
is a `Protocol(ParseFailed)` error. A single-request create is outside the
multi-step partial-commit contract.

## Message hydration

`thread_hydrate` calls `users.threads.get` and projects each message.
The Gmail client checks the returned thread id and each message's thread id.
It also checks the message id on every `users.messages.get` response.
A mismatch fails with `Protocol(ContractViolation)`. This keeps unrelated
MIME bytes and attachment handles out of the same message and leaves
inventory repair pending for the requested id.

`message_hydrate` picks the cheapest format for the `HydrationProjection`,
maps label ids to `MembershipScope::Label` memberships and canonical flags, and
lists attachments for both full projections.

Address fields: every repeated From, To, Cc, Bcc and Reply-To is read in wire
order with the shared address parser, including quoted pairs and RFC 2047
display names. Accepted addresses survive malformed siblings, and any
rejection marks `Message.incomplete` in every projection, so users keep
readable mail and see that the recipient list is incomplete before relying on
reply-all. Inventory and hydration share References
parsing, the shared reader `parse_references_allowing_bare`: bare ids, a
quoted local part kept whole, empty and malformed candidates dropped, and
bare `a@b` words outside brackets still yielded.

### Body and files

`pim/hydrate.rs` adapts Gmail's part tree to the shared selector, which decides
what is text and what is a file (`reference/mime.md`, "Body selection"). Gmail
sends the bytes of a part in `body.data` or keeps them behind a
`body.attachmentId`. An Outlook user must not see the difference, so the second
kind enters the tree as `PartBody::External` and follows the same rules.

- **Names**: the name is that of the part's own header fields, read by the shared
  parser. A name can make a file of a part, and a draft edit, which reads the raw
  message, has to agree with what the user saw. Gmail's `filename` fills in only
  for a part with an `attachment` disposition that names nothing, and not in a
  draft.
- **Types**: the type is Gmail's `mimeType`, the one Gmail built the tree with.
  The `Content-Type` header adds the parameters, such as the charset, and the
  type where `mimeType` is unusable.
- **Bytes**: body data is base64url-decoded once and treated as
  transfer-decoded. An omitted size is unknown, not zero. A text body with no
  data, a size of zero and no attachment id is complete and empty, so users see
  no download warning for blank mail. No bytes where Gmail states a size above
  zero is a loss.
- **Files**: both full projections list them in message order. An external one
  has `AttachmentSource::Blob` in both. For one in `body.data`, `Full` has the
  decoded size with `AttachmentSource::None`, and `FullWithBlobs` the bytes with
  `AttachmentSource::Inline`.
- **Forwarded messages**: a `message/rfc822` part is one file, although Gmail
  lists the parts inside. If Gmail supplies those without the message itself,
  they are all listed as files.
- **Unread containers**: a multipart with content whose parts Gmail does not list
  enters the tree as a leaf, and the selector keeps it as a file.

Hydration fetches the external text that the selector shows, one part after the
other. A failure that a retry, a login or an administrator can fix fails the
read. After any other failure, a 404 included, the part is
`PartBody::Unavailable`, and the user reads an older version or the rest
(`reference/mime.md`, "Lost versions").

`Message::incomplete` is set by a missing payload, a forwarded message as above,
and what the selector reports (`reference/mime.md`, "What a reader gets"), which
includes a part whose bytes are missing or malformed.

## Blobs

`open_blob` decodes the `BlobHandle.id` (JSON `{ message_id, attachment_id }`),
fetches the attachment, base64url-decodes it and emits one `Final` batch then
`Done`. Blob keys own their encoding, so string-only serialization can't mint
an empty handle. A malformed handle has no parent scope; a valid one anchors
errors to its message, and a blob 404 is `NotFound(Message)` for that parent.
`open_raw_rfc822` fetches `format=raw`. Their `bytes_in` rules are on
[account.md](account.md#per-batch-byte-accounting).

`open_blob_range` always returns `Unsupported(OpenBlobRange)` with
`UnsupportedReason::RangeTransport`, including for a forged handle claiming
range support: attachments have no byte-range transport, and an empty stream
would end silently for a consumer awaiting bytes.

## Bulk mutation pipeline

`bulk_set_flags`, `bulk_move`, `bulk_move_from` and `bulk_destroy` share one
`mutation_stream` driver. Gmail is why `bulk_move_from` exists: `batchModify`
adds and removes labels in one request, so the source detach is free, where a
destination-only move would force one `remove_from_container` per id.
`bulk_move` is `bulk_move_from` with no source.

The driver drains up to 1000 ids per round (the `batchModify` and
`batchDelete` cap) and translates the operation once per stream: `SetFlags`
through `translate_flag_op`, `Move` through `move_patch` and the relocation
rule. It reads one item ahead at the 1000-item boundary, so the last batch is
always `Final`, even for a multiple of 1000, followed by `Done(None)`. Each
request's verdicts are emitted before the next request, warning or
termination; normal exhaustion emits exactly one `Done`.

### Label bodies and 404 bisection

Two caps bound one `batchModify`: `GMAIL_BATCH_MODIFY_LIMIT` (1000) on ids and
`GMAIL_MODIFY_LABEL_LIMIT` (100) on each of `addLabelIds` and
`removeLabelIds`. The label cap is documented for `users.modify` and unstated
for `batchModify`; the two share one path and Gmail only recommends staying
under 500 labels, so every request is held under the documented figure.
`mutation::batch_modify_bodies` lowers a patch onto as many capped bodies as
its longer label list needs. Bisection can't fix an over-long label list,
since halving ids leaves it as long, so without the split a label-heavy
account would 400 on every exact set. Splitting is sound because the patch is
state-independent (see [Exact set](#exact-set)). An account under the cap
sends one request.

Gmail rejects a whole multi-id `batchModify` with 404 when any one message is
absent. For each body the driver bisects that body's ids, keeps successful
sub-batches live for later bodies and reduces 404 sub-batches to singletons;
a singleton still answering 404 gets `NotFound(Message)` and is dropped from
later bodies. Bisection takes logarithmic rounds for sparse failures instead
of one request per message. Once bisection starts, it and every later
`batchModify` in the mutation batch share a 128-request budget (6,400 quota
units), room for a 100-body patch plus one missing id in a full batch while
stopping mass-delete fan-out (an all-404 split could otherwise reach 1,999
calls). Exhaustion is `Internal(LimitExceeded)` with acknowledged evidence;
resolved outcomes stay and unvisited ids are unreported. The detector sees
HTTP status only, so it can't tell a missing message from a missing label if
Gmail uses 404 for both.

The driver tracks acknowledgements per id across bodies. An id is `Applied`,
or `Downgraded` for unsupported flags, only after every body succeeded. A
permanent non-404 failure on a later body after an earlier body was
acknowledged is `Uncertain` with the failure attached, since part of the patch
was applied.

### Destroy and the Trash fallback

`Destroy` sends `users.messages.batchDelete`. A parsed 403 reason of
`forbidden` or `insufficientPermissions` falls back to a label patch moving the
messages to `TRASH`: the ordinary `gmail.modify` scope can do that but not
delete, so the fallback is the designed path, not a misconfiguration. An
unparseable 403 is an ordinary classified failure. The reason is read from
terminal response evidence only when no earlier attempt may have committed:
attempt history saying the delete may already have applied blocks the
fallback, since a second write needs reconciliation first.

A successful fallback is `MutationSuccess::Downgraded { actual:
MovedToContainer(TRASH) }`, never `Applied`: the messages still exist, and
reported as `Applied` they would return on the next pass and be destroyed again
in a permanent reconcile loop. `bifrost-sync` treats the downgrade as final
and never reads it back against the destroy target. The driver records the
actual effect in the per-id ledger before dispatching, publishes each trash
sub-batch as it finishes, and keeps failed and uncertain ids in their lanes.

Destroy reassertion stays safe on stable ids even through the fallback: an
uncertain delete should converge to absence for the user. An uncertain
fallback observed as present may reassert, repeat the fallback and end
`Downgraded`; a `batchDelete` that now succeeds fulfils the original request.
Each reassertion may pay another 50-unit refusal first; a reported
`Downgraded` is not replayed.

### Outcomes

The driver classifies results:

| Situation | Per-id outcome |
|---|---|
| Batch succeeded | `Succeeded(Applied)` |
| Empty patch | `Succeeded(Skipped)` |
| Destroy fell back to Trash | `Succeeded(Downgraded { MovedToContainer(TRASH) })` |
| Some flags unrepresentable, the rest applied | `Succeeded(Downgraded { FlagsPartiallyApplied { unsupported } })`, then `WarningKind::UnsupportedFlags { flags }` |
| No representable flag at all | `Failed` with `Unsupported(UpdateFlags)`, then `WarningKind::UnsupportedFlags { flags }`. Gmail sends no request. |
| Non-label move scope | `Failed` with `Request(Malformed)` |
| Other non-404 error | `Failed(BatchFailure)` via `mutation_error`, or `Uncertain` if an earlier body was acknowledged |
| Retry-class or auth-class error | Stream-level `Terminated`; see below |

An all-unsupported operation can't be `Downgraded`, whose contract in
`bifrost-types` requires that the target changed, and can't be `Skipped`,
which claims the target was already in the requested state.

`mutation_error` translates the error once and fans one `Failed` per id out
over the shared `Arc`-backed `AccountError`. On a terminating error, ids with
an earlier acknowledged body are `Uncertain`; dispatched ids without one use
`ItemOutcome::from_submission_error`, so a transmission-ambiguous request (an
`InFlight` `batchDelete` included) is `Uncertain`; unattempted ids stay
unreported for re-issue. Submission evidence never replaces the per-id facts.

### Stop and shutdown

Each bulk submission registers its stop with the account, and close stops
them synchronously. A stop ends input collection and fences every request in
the submission: label refresh, bisection, later bodies and the Trash fallback.
The transport checks admission on every wire attempt, after capacity, holds
and credentials are ready. An Outlook user detaching an account expects
decided results to stay visible and queued work to stop.

`outcomes_before_stop` is the one projection for shutdown and other terminal
errors:

- Targets still kept off the wire report `StoppedBeforeDispatch`.
- A partial label write stays `Uncertain`.
- When stop races a ready response, the request is polled first, so a
  completed answer is kept.
- A request already admitted at the wire is `Uncertain` with `InFlight`
  evidence, then `Terminated`.
- A clean stop ends the stream after accounting for buffered targets.

Stopped and uncertain verdicts are published on non-final pages. Unlike the
read streams, the driver can't end silently, because a mutation's outcome is
owed.

## Flag translation

`flags.rs` translates between Gmail labels and flags. `GmailLabelId`
classifies system ids, categories and opaque user ids. `GmailLabelType`
decodes ownership as User, System or Unknown; missing or unknown ownership is
conservative in exact replacement. `GmailFlag` owns parsing and display for
both directions. It rejects empty label ids, keeps opaque ids case-sensitive,
and accepts empty names and names with colons, so a renamed label keeps its
identity when a queued mutation replays.

Labels project to flags:

| Label | Flag |
|---|---|
| `UNREAD` | Absence of `\Seen` |
| `STARRED` | `\Flagged` |
| `DRAFT` | `\Draft` |
| `IMPORTANT` | `$Important` |
| `INBOX`, `SENT`, `TRASH`, `SPAM`, `CHAT` | None: folder-like |
| User labels and `CATEGORY_*` | `$gmail-label:<id>:<name>` |

System labels compare case-insensitively. A `$gmail-label:` flag compares both
fields exactly and is built with `Flag::literal`, which consumers building such
tokens must use too, so labels whose ids differ only in case stay distinct in
hydration, exact sets and fingerprints. A canonical flag set is hashed
(FNV-1a) into `Fingerprint.flags_hash`.

### Reverse translation

`translate_flag_op` handles `Add`, `Remove`, `Patch` and `Set`:

- A `$gmail-label:` flag resolves on its id alone; the name is advisory, so a
  server rename doesn't invalidate a queued mutation. User and `CATEGORY_*`
  labels resolve.
- Reserved system ids such as `INBOX`, `TRASH` and `UNREAD` are refused in this
  lane, so a forged flag can't bypass the relocation patch or contradict
  `\Seen`.
- An id absent from the vocabulary forces one serialized `labels.list` refresh
  and a retry; if still absent, it is unsupported.
- `DRAFT` and `SENT` are read-only: Gmail answers 400 for either in either
  list, so neither reaches the wire, even as a crafted `$gmail-label:SENT:...`.
  A requested `\Draft` or read-only label flag goes to `unsupported_flags` and
  the partial-application path. Their omission from a `Set` is not reported:
  draft-ness and sent-ness are structural, every exact set omits them, and
  reporting it would make `Applied` unreachable for `Set`. A `Set` omitting
  `\Draft` on a real draft would need a read-back this layer lacks.
- Any other unrecognized flag goes to `unsupported_flags`, and its
  representable siblings are still applied.

### Exact set

`Set` builds an add/remove patch over the writable canonical flags plus the
user label vocabulary, so an exact set names every known user label it omits,
and `removeLabelIds` grows with the account's label count. `CATEGORY_*`
labels are exempt both ways: Gmail's classifier owns them.

The vocabulary-sized removal list is load-bearing. One `LabelPatch` is applied
to up to 1000 ids, which is sound only because it is state-independent: it
asserts the same absolute set whatever each target has, so it is idempotent and
immune to a concurrent label change. A diffed patch would need a `messages.get`
per target (20 quota units each), split one `batchModify` into one call per
diff, and open a lost-update window: a label another client adds after the
read would survive an exact set meant to clear it. The engine's read-back
guard verifies after the write, so it doesn't close that window.

## Flag observation and reassertion

The account declares flag and destroy reassertion safe on stable Gmail ids.
`gmail_flag_target`, the flag judge, uses the label snapshot and the write
translator, compares labels by id rather than name, and reads `\Seen` as the
inverse of `UNREAD`:

- A named `\Draft`, unsupported tokens, invalid operations and an unfetched
  vocabulary are Indeterminate.
- `Set` leaves categories, an omitted `\Draft` and labels outside the snapshot
  alone, as writes do.
- The judge clones the vocabulary and translates once per observed id, costing
  O(ids x labels); this is accepted.

Two sources of bounded futile reassertion are accepted: a stale snapshot, and
Gmail's classifier re-adding `IMPORTANT` after a write, which makes a target
unsatisfiable so it spends its remaining attempts.

## Caller versions on mail

Gmail history ids can't condition `batchModify` or `batchDelete`, and
`batchModify` has no conditional primitive. Inherited versioned bulk methods
refuse supplied versions per target before I/O and send only the unversioned
targets. Gmail accepts no client-mintable idempotency header on these
endpoints, so none is sent; cohort correlation stays in `bifrost-sync`.
