# Sending, drafts and scheduled sends

This page covers the submission doors: `send_message`, `send_raw_message`
and `draft_send`, how a send's outcome is read and reported, identity
selection and send-as, the draft doors including draft update as a
replacement Email, and scheduled sends with their cancel, reschedule and
recovery rules. How a partial commit is classified in general is on
[errors.md](errors.md#partial-commit-evidence).

## Send doors

Every send door submits through one request and reads its outcome from the
submission and the implicit `Email/set` RFC 8621 section 7.5 runs for an
`onSuccess*` argument.

- **`send_message`** creates the draft Email and an `EmailSubmission` in one
  request. The submission names the Email by creation id (`"emailId":
  "#c0"`; RFC 8620 section 5.3), never a nested `#emailId` result reference,
  which RFC 8620 section 3.7 resolves only on method arguments. It then sets
  `onSuccessUpdateEmail` to Sent. With `save_to_sent == Some(false)` it
  instead creates the Email held (see
  [Declined Sent copy](#declined-sent-copy)).
- **`send_raw_message`** imports the uploaded blob, then submits it (`#i0`).
  It never rewrites the caller's bytes. A declined Sent copy imports it held.
- **`draft_send`** submits an existing draft and moves it to Sent, or, when
  the copy is declined, takes it out of Drafts (see
  [draft_send](#draft_send)).

`SendRequest::validate_recipients` runs before identity lookup or submission
for immediate and scheduled sends, with `Protocol::Jmap`; empty To, Cc and Bcc
is `Request(Malformed)`. The Drafts and Sent role lookup (`role_mailboxes`, one
`Mailbox/get`) runs before any write on all three doors; its errors keep the
public send operation and the read's evidence with an idempotent override, as
an Outlook user expects a transient lookup failure to retry without checking
whether the message was sent. Submission creates omit `undoStatus`, which the
server sets.

The `onSuccessUpdateEmail` payload (`EmailPatch::submitted_to_sent`) is built
from dotted paths, as in RFC 8621 section 7.5's example:
`mailboxIds/{draftsId}: null`, `mailboxIds/{sentId}: true`,
`keywords/$draft: null`. Assigning `mailboxIds` whole would drop unrelated
memberships the message holds. A restamped import already lacks `$draft`,
so its Sent move omits the keyword change. If the server runs the patch
after a cancel, it can still move the copy to Sent, but the copy remains
editable. With no resolvable Drafts mailbox the drafts
path is omitted, and the message gains Sent and keeps what it had. Repeated
on-success Email patch builders for one submission keep earlier entries, for
creation-id and existing-id references alike.

### Read receipts

`send_raw_message` submits with no explicit envelope, except for a read
receipt: a top-level `multipart/report` whose `report-type` is
`disposition-notification` (RFC 8098) or `global-disposition-notification`
(RFC 6533) is submitted with an empty `mailFrom`, the null reverse path RFC
8098 section 3 asks for so a receipt never bounces to someone who did not ask
for mail, and RCPT TO from its own To, Cc and Bcc, one per mailbox, first
spelling kept. The rule is `bifrost_mime::HeaderMap::read_receipt_recipients`,
the one IMAP submits by. These are `Request(Malformed)` before any call:

- a second Content-Type field beside such a declaration
- more than one `report-type` (repeated, plain beside an RFC 2231
  continuation, or a repeated section)
- a `report-type` in RFC 2047 encoded-word form
- a malformed header line
- recipients that fail the checked address grammar or name nobody

A server that refuses the empty `mailFrom` refuses the submission, and that
refusal is reported, never retried with a non-null path.

## Reading a send's outcome

The submission result is examined before the preceding Email create or import
result, so a malformed Email result cannot hide an acknowledged submission.

### The implicit Email/set

All three sends read the per-item answer of the implicit `Email/set`, keyed by
the Email's native id, through one classifier (`take_implicit_email_set`):

| Implicit answer | `SentCopy` on the Sent move |
|---|---|
| `updated` | `Filed` with the Email's owner-qualified id |
| `notUpdated`, or a method error other than `serverPartialFail` | `NotFiled { MoveRefused }` |
| Absent, undecodable, `serverPartialFail`, or silent about the id | `Uncertain` |

Both refusal and uncertainty carry a `Warning`, with no `AccountError` that
might invite a resend. An explicit `notFound` reports the Email was gone when
the server tried to file it; other refusals warn that the Email may remain in
Drafts. A send that declined its Sent copy asks for no such step from
`send_message` and `send_raw_message`, and its Sent copy is `NotRequested`.

The receipt id of an immediate send is `SubmissionRef::Message` of that Email
(`submitted_email_ref`), unless the Email is known to be gone (`notFound` for
the move, or removed after a declined Sent copy), when it is
`SubmissionRef::Correlation`. A refused or unconfirmed outcome stays
`Message`, since the Email may still be there.

Whenever the implicit step was refused or not confirmed, `SendReceipt::staging`
names the Email by its owner-qualified message id, with
`StagingAction::FileToSent` and
`StagingOutcome::{Refused, Unconfirmed}`: an enterprise user expects a sent
message never to sit unseen in Drafts looking unsent. It is a message id, not
a `DraftHandle`, so it is never offered for editing or sending again. A
refusal proves the step changed nothing, not where the Email is; an explicit
`notFound` names nothing. A scheduled send's surviving Email backs its pending
submission and is what a reschedule resubmits, so it is not cleaned up; its
staging warnings say the message was scheduled, not sent.

The implicit response carries the post-move state, which the send paths use
for their compare-and-swap cache advance; `draft_send` probes only when it
cannot supply a nonempty state. The post-submit probe is best effort, since a
cache refresh cannot reverse a committed send.

JMAP send receipts leave `recipients_not_accepted` empty. `EmailSubmission`
exposes `delivery_status()`, and each entry `smtp_reply()` and `delivered()`,
but these describe asynchronous delivery progress, not this call's acceptance:
a negative result can follow an accepted submission, and an enterprise user
expects later non-delivery to arrive as a delivery report without being
invited to repeat the send. These doors do not poll delivery status.

### Naming the submitted Email and submission

Every send door (`send_message`, `send_raw_message`, `draft_send` and the
reschedule replacement) sends an empty `createdIds`, which asks the server for
the map (RFC 8620 section 3.3). The response envelope keeps `createdIds` raw,
so a malformed map never fails the decode of an acknowledged send.

After an acknowledged submission, the submitted Email is named by up to three
sources (`submitted_email_id`): the create or import answer's id, the
`createdIds` entry for its creation id, and the `emailId` the correlated
submission echoes. Every source that names an id must name the same one. Any
of these is `Protocol(ContractViolation)` and identifies nothing:

- a source naming an Email beside a refused create
- two sources that disagree
- a malformed `createdIds` entry: not a string, empty, not a valid native id,
  or a key repeated with different values (which a JSON parser would collapse
  last-wins)

That contradiction stays an error whose record commits the submission
(`Blocking`) and records a `Created` step with unknown targets only when the
create's own answer proved one, never beside a refused create.

The submission is named from two sources (`named_submission`): the create's
answer id and the map's `submit0` entry. Agreeing sources, or one alone, name
it; disagreement, a malformed or empty entry, or a map that is not an object
names nothing, which costs only the handle: a disputed id is never published.
A submission refusal or `stateMismatch` beside a `submit0` entry is
contradicted by the server's own record of a create, so it is an uncertain
submission, never retried by the guarded loops and never followed by Email
cleanup, since the message may be queued.

### Unidentified sends

A create that was not refused but named no usable id (or went unanswered),
with no source naming one, is still a sent message: the submission's
`#<creation-id>` resolves only once the Email exists. Such a send is `Ok`
(`unidentified_receipt`): an enterprise user expects an accepted send shown as
sent or scheduled, not a failure inviting a duplicate.

- An immediate send's receipt is `SubmissionRef::Correlation` over
  `jmap-submission:` plus the owner-qualified submission id, or `jmap-local:`
  plus 128 random bits when the submission was unnamed too (a process-local
  clock-and-counter token if entropy fails).
- A scheduled send is `Scheduled` with its handle, else
  `ScheduledUnidentified` over the submitted Email's id or such a token, on
  this path and on a scheduled `send_message` alike (`scheduled_ref`).
  `scheduled_sends_list` can recover the handle.
- The implicit transition is observed but no per-item answer can be
  attributed, so the Sent copy is `Uncertain` (or `NotFiled` on a method-level
  refusal, `NotRequested` when it was declined), never `Filed`, and `staging`
  keeps its warning with `email: None`.

An empty id never becomes an `ObjectId`. How id-less creates are reported on
other doors is on
[errors.md](errors.md#acknowledged-creates-without-an-id).

### Refused submissions and cleanup

After the Email create or import succeeds, only a submission `notCreated`
entry or a correlated method-level error other than `serverPartialFail`
permits a best-effort destroy, and that destroy is guarded
(`discard_created_send_email`). Once the refusal is answered the Email is a
visible draft, and an Outlook user expects a refused send to leave no stray
copy but never to lose what another device or delegate did with it meanwhile.

- The destroy runs under `ifInState` set to the `newState` of the send's own
  create or import answer. A `stateMismatch` is rechecked with
  `Email/changes` from that state: an Email named in `updated`, `destroyed`
  or `created` is kept, an untouched one retried under the walk's `newState`
  (three attempts, eight pages per walk).
- Before every attempt an `EmailSubmission/query` asks whether a pending or
  final submission names the Email, since a submission need not move Email
  state. One that does keeps the copy and marks its `Created` step
  `Blocking`; a copy kept because the walk found it changed is queried again.
- That query (`email_submitted`, shared with `draft_update`,
  `draft_discard`, `draft_send` and reschedule) takes an empty answer as
  proof only from position 0 with a positive `limit`; any other empty page
  fails closed.
- No usable anchor state, a failed or uncorrelated changes walk, a failed
  query or exhausted attempts keep the copy. A kept copy records no
  compensation and adds a support-only note; a destroy answered `notFound`
  records none either. A missing `destroyed` answer is `Unconfirmed`.
- A submission created between the query and the destroy without moving Email
  state is not seen.

A proven submission refusal can destroy only an Email this call created,
never a caller-owned draft, and cleanup runs after the cache advance. Its result is a
compensation naming only that `Created` step. Cleanup errors keep their own
hints, scopes and causes and never replace the primary refusal. A
`serverPartialFail` submission may have changed server state and is excluded:
the Email stays, with Uncertain Submitted and committed Created facts.

The Email leg of a failed submission is classified once (`email_leg`):

| Email leg | Record |
|---|---|
| Identified create | Committed `Created`, compensated on a proven refusal |
| Create answered with no usable id | Committed `Created` with unknown targets |
| Unanswered, contradicted or undecodable create | Uncertain `Created` sibling |
| Answer id the `createdIds` map disputes | Unidentified |
| Create proven without an id, or silent | Recorded by the map's id, so the user can find the copy; only an id the create's own answer named is destroyed |
| Refusal beside a map entry | Uncertain |

Beside a proven submission refusal, the unidentified and uncertain legs are
`AuxiliaryResidual`: the user can retry without first finding an unidentified
working copy. A proven Email refusal that explains why the submission could
not resolve its reference stays a support-only diagnostic. A missing,
undecodable or incomplete submission result keeps the Email and the leaf
classification with an Uncertain `Blocking` Submitted primary, requiring
reconciliation before another send.

A scheduled send validates the created submission id. Missing usable Email or
submission ids after an acknowledged creation are committed unidentified
`Blocking` effects with an effectless extraction primary, projecting
`PartialCommit` with `CheckTarget` and `ObserveOnly`. See
[Partial commitment](../error-model.md#partial-commitment) for the replay
rules.

An immediate send's `EmailSubmission/set` create uses the same wire refusal
evidence as a reschedule replacement (see
[errors.md](errors.md#partial-commit-evidence)): a 501 with no earlier
possibly committing attempt is a proven refusal, an ambiguous 5xx leaves the
submission uncertain. Method-level and per-item refusals keep their typed
handling.

## Identity selection

Every submission create has an `identityId` (RFC 8621 section 7 gives it no
default), resolved in `sync/pim/settings.rs` from one `Identity/get` of the
submission account before any write: by id when the request names one, else a
full listing. A failed read has idempotent recovery.

A full listing is an `ids: null` read, which RFC 8620 section 5.1 lets a
server refuse with `requestTooLarge` once the account holds more identities
than `maxObjectsInGet`, and JMAP gives no way to page it. That refusal proves
no identity, so the send refuses `Unsupported(IdentityListingTooLarge)` before
any write, keeping the server's code as evidence. The reason is separate from
`IdentitySelection` because the remedy differs: an ambiguous choice is settled
by naming an identity, while an unlistable account cannot offer one, and a UI
should say the account has too many identities. `identities_list` refuses the
same way (`listing_too_large`); a by-id read the server refuses stays
`Request(PayloadTooLarge)`. The raw lane and `draft_send` always list.

The identity is chosen in this order:

1. An explicitly selected identity always wins. Its id must name the account
   it is used on; one naming another account or none is
   `Unsupported(IdentitySelection)` before the lookup.
2. The identity covering the author: exact over a same-domain wildcard, then
   by id, never the server's row order.
3. The account default: the first discovered own address (login address,
   Principal address and aliases, then session username) that is the address
   of exactly one concrete identity (exact mailbox match on any hint first,
   then case-insensitive, since a login address is often typed in another
   case), else the account's only concrete identity. A listing with a
   repeated, contradictory or unreadable row proves no default.
4. With no default, `Unsupported(IdentitySelection)`.

Addresses compare as addr-specs (`bifrost_mime::parse_addr_spec`): the domain
ASCII case-insensitively, the local part exactly after a quoted string is
unquoted, so an identity `alias@x` covers a raw From `"alias"@x`. A bare `*`
local part is a wildcard, a quoted `"*"` a literal mailbox. A row without an
id, or whose email is not one addr-spec, is unreadable and never selects; a
by-id read whose correlated row has such an email refuses as an identity with
no usable address.

Bifrost selects an identity; it does not judge permission. A personal or
`OnBehalfOf` From no identity covers stays on the wire with the default
identity, because a server may permit an alias it does not list, and a
refusal arrives as `forbiddenFrom` / `forbiddenMailFrom` (`PermissionDenied`
with the code in wire evidence). A structured send with no `from` takes the
resolved identity's address, so a scheduled send with neither `from` nor
`identity` schedules as the user's own identity. A wildcard identity never
supplies From. The explicit envelope follows From, deduplicates RCPT TO, and
is sent on every structured send. `send_raw_message`'s identity covers the
message's completely parsed From list, else its single Sender, else is the
default.

### Send-as and on behalf of

`SendRequest::send_as` routes a send to a seeded shared account advertising
Submission, resolves the shared identity the same way (no own-address hint
applies), and submits with it. Scheduled send-as is unavailable. The send-as
branch runs before the primary account's Submission check.

- **`As`** makes the shared mailbox the author. A `from` exactly equal to one
  of the mailbox's concrete identities selects it, which is the door to a
  multi-identity mailbox, since the consumer cannot list shared identities.
  Any other `from` is overridden by the mailbox default.
- **`OnBehalfOf`** keeps an explicit author, as Graph does, selects the
  identity covering it, and names the authenticated user as Sender: the first
  discovered own address (login address, then Principal address and aliases,
  each kept only when it is one addr-spec), else the default identity of the
  user's personal Submission account (the registered default when the
  session marks it `isPersonal`, else the session's only personal Submission
  account). The session username alone is never the Sender, since RFC 8620
  makes it a credential name. With neither, the send refuses
  `Unsupported(IdentitySelection)`: an Outlook user sending on behalf of a
  mailbox expects the recipient to see the delegation. Such a send lists the
  personal account's identities first, so naming the shared identity does not
  spare that read.

Every id a send-as returns is owner-qualified: `SendReceipt::id`,
`SentCopy::Filed`, and the Email and Submission targets of a partial-commit
record. The wire keeps the native id. Send-as routing precedence is feature
availability, scheduled-send support, known mailbox, then that mailbox's
Submission capability; the unknown-mailbox branch is `Request(Malformed)`
without an unsupported reason.

## draft_send

`draft_send` reads the EmailSubmission state, the staging Emails linked to the
draft, then the addressed Email's keywords and From, and last the identities
and the Sent and Drafts roles (one `Mailbox/get`). Explicit absence is
`NotFound(Message)`. Draft and identity read failures have idempotent
recovery, since submission has not run.

- **Author.** `header:From:all` must hold exactly one raw field and
  `Email.from` one usable address; otherwise `Request(Malformed)` before
  staging or submission. Its identity is resolved from the saved From through
  the same `Identity/get` a send makes; an unusable From or unresolvable
  identity refuses before submission.
- **Eligibility** is `draft_update`'s `check_editable`: a missing `$draft`
  (an omitted keywords property included), `$bifrost-held`,
  `$bifrost-consumed`, or a pending or final `EmailSubmission` naming the Email (one `EmailSubmission/query`
  through the owner's Submission view) refuses `Unsupported(RequestShape)`
  scoped to the message before any write. Keywords are case-insensitive. An
  Outlook user expects a stale handle to refuse after a successful move clears
  `$draft`, and a message already scheduled or sent never to go out again
  because a failed Sent move left `$draft` set.
- **Guarded submission.** Each attempt first reads the EmailSubmission state
  (before the draft read and the query) and submits under `ifInState` with
  it, so of two concurrent sends of one draft only the first create lands;
  the other answers `stateMismatch` and re-runs the preflight, which finds the
  winner and refuses. Up to three attempts absorb unrelated submission
  traffic. An import conflict permits another attempt only if the server
  also refused the submission. A scheduled release time is rechecked before each dispatch.
- **Envelope.** An immediate send lets the server derive the envelope. A
  scheduled one (a positive `maxDelayedSend`) validates the instant, reads To,
  Cc and Bcc, and sends an explicit envelope with `holduntil`; missing
  recipients refuse before submission. The envelope reflects the addressing
  read before the write.
- **Sent copy.** With `save_to_sent = Some(false)` nothing is filed and the
  receipt says `SentCopy::NotRequested`; see
  [Declined Sent copy](#declined-sent-copy).

A server that purged a `final` submission, or a relay that discards
submissions once accepted, hides an earlier send from the eligibility check.

### Declined Sent copy

An Outlook user who declines the copy expects the message gone from Drafts
once it went out, and never a message they filed in another folder to
disappear. They also expect to find a message they stopped in the Outbox. RFC
8621 runs `onSuccessDestroyEmail` on acceptance, while a server may report
even an immediate send as pending, and let it be cancelled, for as long as it
is handing it off. So all three doors submit such an Email
[held](#held-schedules), and `sync/pim/declined.rs` settles that of an
accepted immediate send by the submission's `undoStatus`, from the create's
answer or a read:

| Submission | Email | `SendReceipt::staging` |
|---|---|---|
| Final | Removed | None |
| Pending | Stays held | `Held` |
| Canceled | Stays held for the cancel, for the submission that replaced it, or for the [sweep](#recovery-sweep) if the hold could name it as its [carrier](#held-schedules). Otherwise [the user](#abandoning-a-claim) takes it back | `Held`, with a warning when the send was cancelled |
| Not readable | Stays held | `Held` |

A submission answered `notFound` counts as final only under the very
EmailSubmission state its create produced: that is a relay which keeps no
record. Under any other state another client may have cancelled it and
destroyed the record.

The Email is removed only while no [queued](#pending-or-final) submission names
it and no claim is on it, under `ifInState` of the read that preceded that
evidence:

| Mailboxes of the Email | Write |
|---|---|
| Drafts only | Destroy |
| Drafts and others, or others only | Leaves Drafts, `$draft` off, `$bifrost-consumed` on; every other mailbox keeps it |

A `stateMismatch` or an unconfirmed answer reads and decides again, three
attempts in all, so a destroy whose answer was lost is recognized.
`$bifrost-consumed` ends the Email's life as a draft: every draft door refuses
it even if a stale flag write puts `$draft` back.

The decline needs a Drafts role to tell a working copy from a filing, and
refuses `Unsupported(MissingMailboxRole)` before submission without one; the
draft needs no Sent role.

The receipt id is `Correlation` once the Email is gone and `Message` while it
exists. An Email that was not removed is reported in `SendReceipt::staging`
with `StagingAction::RemoveFromDrafts` and never fails the send. The record is
a message id: `draft_discard` refuses the Email, and a consumer cleaning up
takes it out of Drafts rather than deleting it. `Held` asks for no cleanup: the
[sweep](#recovery-sweep) removes the Email once the send is final, and
bifrost-sync runs it soon after the send. The send doors do not sweep, because
that would delay the receipt of an accepted send, or lose it with a dropped
call.

A repeated call after a finished immediate declined send never sends again: it
answers
`NotFound(Message)` when the draft was destroyed and `Unsupported(RequestShape)`
when it was kept for another mailbox, unless a surviving staging Email lets it
report the earlier send.

### Staged send for an origination instant

`send_message` sets `sentAt` from `SendRequest::origination_date` (refused
before any request when out of range, see
`SendRequest::resolve_origination_date`) and leaves it to the server when
`None`. A caller-chosen `SendRequest::message_id` is validated at the same
point and written bare as `Email.messageId`. RFC 8621 makes a stored Email's Date immutable, so `draft_send` with
an origination instant sends a staging Email in the draft's place
(`sync/pim/staged_send.rs` has the full rules):

1. The draft is downloaded, its `Date` set to the instant and its
   `Message-ID` minted fresh.
2. The result is imported without `$draft`, in Drafts, with the linkage
   keyword and the draft check of
   [Proof of an earlier send](#proof-of-an-earlier-send), `$seen` and the
   draft's own keywords (see below), held when the Sent copy was declined, and
   submitted in the same request. The
   import is guarded by the Email state that proved the draft live, the
   submission by the EmailSubmission state read before that. The submission's
   `onSuccessUpdateEmail` [records the acceptance](#proof-of-an-earlier-send)
   on the staging Email.
3. The draft is retired (`sync/pim/retire.rs`), by the same rule as an Email
   in [Declined Sent copy](#declined-sent-copy), once the send is accepted,
   whatever the call asked about a Sent copy, so a draft filed elsewhere stays
   there with its stored Date. With no Drafts role it is never destroyed. The
   write is guarded by one read that also shows the staging Email still
   standing for the draft: another client may have cancelled the send, and a
   draft door then removed the staging Email. An unnamed staging Email cannot
   be checked, and the draft stays. A retirement that did not finish is
   reported in `SendReceipt::source_draft`.
4. A declined send then settles the staging Email too. While
   the draft was not retired, the staging Email is the only proof the message
   went out, so it is kept, and for an immediate send reported
   `StagingOutcome::Deferred`.

An Outlook user expects a flag or category set on a draft to be on the Sent
copy, and on the draft a cancelled schedule gives back, so the staging Email
has every keyword of the draft except `$draft` and the
[reserved ones](#reserved-keywords), as the guarded import found them. A later
change to a draft that outlived its send does not reach the sent message.
Unlike a draft sent as stored, the copy is always `$seen`. A message is not
held up by its flags: when the server refuses an import that inherited
keywords of the draft over its keywords
(`tooManyKeywords`, or `invalidProperties` naming only `keywords`) and the
submission is proven refused with it, the preflight and the import run once
more without the draft's keywords, and the receipt does not mention the loss.
A second such refusal drops `$seen` as well, never a marker of the send: an
unread copy in Sent costs the user less than a message sent twice.

Every staging Email [names its draft](#the-draft-behind-a-payload). Even an
immediate send can wait in the queue. An Outlook user who cancels it expects
one editable draft back even if the Sent move failed. An import needs at
least three keywords for a filed copy and five for a held one. A DKIM-signed
draft, a call with no instant, or a draft whose id does not fit in the source
keyword (over 111 octets) submits the stored Email as it stands.

There is no claim on the draft. Every door reads the linked staging Emails
instead. A pending or final submission naming one lets `draft_send` complete
the earlier send, retiring the draft without submitting again. This lets the
outbox finish a send after losing its answer. Only a hold permits removal of
the copy. `draft_update` refuses a draft whose staging Email was sent, and
`draft_discard` removes the draft as a leftover.

An Outlook user expects to be able to stop a future send even when the replay
asks to send now. For held and filed copies alike, the receipt gives a
schedule handle only when the listed submission reads back for this Email as
`pending` with a future `sendAt`. A missing or unreadable answer leaves a
receipt of acceptance without a schedule handle. A held copy then stays
in Drafts. The repeated call's arguments decide neither the schedule nor
the Sent copy.

A staging Email is submitted only by the request that imported it. A repaired import (RFC 8621
section 4.8) is what goes out. An Outlook user expects a queued message to
have the moment they pressed Send and to go out once.

### Proof of an earlier send

A server forgets submissions, Stalwart three days after their send time. A
draft that outlived its send, because the answer was lost or the draft could
not be retired, must not go out again then. So the staging Email says itself
that it was accepted, in a keyword the submission's own patch puts on:

| Keyword | Meaning |
|---|---|
| `$bifrost-sent-for-<sha256 of the account id, a NUL and the draft id>` | The Email stands for the draft with that id, submitted or not |
| `$bifrost-staged-<draft check>` | A placeholder of the import, which acceptance replaces. The patch adds no keyword to those the server took with the import |
| `$bifrost-accepted-<draft check>[-<hint>]` | A submission of it was accepted, `hint` being its [carrier](#held-schedules) |

Where the Email lies is no proof either way: the user files, archives and
deletes mail, sent or not.

Ids may coincide between accounts and between servers, and a copied Email keeps
its keywords. After a mailbox moved to another server, any new draft can have
the id of one sent before the move. So the link names the account, and the
draft check is the first 16 hex digits of the SHA-256 of the draft's message as
stored. Every staging Email states it from its import on, there or in the
[source name](#the-draft-behind-a-payload). A door that finds a draft under the
id downloads it and compares. An Email made from another message is not this
draft's: no door counts, changes or waits for it, whoever submitted or claimed
it. With the draft gone there is nothing to compare or to lose, and the link
decides. If several Emails claim the send then, the receipt names one whose
submission is still listed before any other, and then the one with the newest
`receivedAt`.

The check is over the message because a mismatch lets the draft go out. What is
compared must therefore never change on the server of the send, and a stored
message cannot. A keyword on the draft can be stripped by another client, and a
blob id may be derived from the Email id.

Accepted is not sent, since another client can cancel the send. The carrier says
which submission to look at. A held staging Email has it in its digest keyword,
and a filed one in the accepted marker. It is known only from the create's
answer, so on a filed Email it is written when the draft could not be retired
and when a reschedule ends.

A linked staging Email a pending or final submission names is the send of the
draft, and any other one is judged by what it records (`staged_send::judge`):

| Staging Email | Draft doors |
|---|---|
| Under a reschedule or cancel claim | Refuse with `ConcurrencyConflict`; the message may be about to go out again |
| Its carrier is canceled | Withdrawn. In Drafts alone all three doors remove it first. Elsewhere a held one refuses them with `ConcurrencyConflict`, since the [sweep](#recovery-sweep) would return it beside what the door made of the draft. A filed one stays where it is and loses every keyword that ties it to the draft |
| Accepted, and its carrier is not listed, or it names none and no canceled submission names the Email | The send went out as far as anyone can tell. `draft_send` completes it like a listed one, `draft_update` refuses and `draft_discard` goes on |
| A submission names it or a claim is on it, it states no check, and its message is not the draft's (`Date` and `Message-ID` aside); or it states two checks | It may be the send of another draft. `draft_send` and `draft_update` refuse `Unsupported(RequestShape)`; `draft_discard` goes on |
| It names no carrier, and a canceled submission names the Email | Nothing says whether that cancel stopped the message. `draft_send` and `draft_update` refuse `Unsupported(RequestShape)`, so no outbox repeats the call. `draft_discard` goes on |
| Not accepted, for an hour after its import | `draft_update` and `draft_discard` refuse with `ConcurrencyConflict`, since its request may still submit it; `draft_send` ignores it |
| Not accepted, later, filed anywhere but Drafts alone, or not held and carrying `$draft` | The user's own. Never destroyed, and it blocks nothing |
| Not accepted, later, in Drafts alone | A leftover: `draft_update` and `draft_discard` remove it; `draft_send` ignores it |

A receipt states that the server accepted the message, and nothing that
happened later. So completing a send the server no longer lists is as true as
the first receipt would have been, also when another client cancelled it
since. A held staging Email stays then, reported `NotAttempted`, because no
final submission was seen; it is [the user's](#abandoning-a-claim) to take
back.

A staging Email is removed, or loses its tie, only under the state of one read
that also shows its draft still an editable draft. With the matching
guard on the retirement of the draft, the two never both disappear.

Accepted limits: a non-bifrost client sending the draft; a user who deletes a
staging Email that is proof of a send; and a server that forgets an accepted
submission whose acceptance patch was refused or has not run yet. That staging
Email cannot be told from one whose submission was refused. Holding the draft
back for it would block every resend after a failed cleanup. Staging Emails of
bifrost 0.2 have no marker and are in the same position. Their link hashes the
draft id alone and is still looked up, and no check counts beside it. One that
no submission names counts as a leftover only if its message matches the
draft. Where the server repaired such an import, its message no longer compares
equal, and the draft is refused while the submission is listed or a claim is on
the Email. A copy from another account looks the same. An Outlook user who meets
that refusal can look in Sent, while a message that went out twice cannot be
taken back. Two drafts that differ only in `Date` and `Message-ID`
cannot be told apart by it.

The proof holds across a move that keeps the account id and the octets of
messages. If the move
rewrites a draft and keeps its id while the answer of its send is outstanding,
the replay sends it again. A draft with the very octets of one sent before the
move, under the same id, passes for that one.

## Drafts

`draft_create` works against Drafts and creates through the primary
Submission account when it exists, else the primary Mail account. Draft
handles are owner-qualified. `draft_update`, `draft_discard` and `draft_send`
route the handle to the Mail account it names, whichever account is the
Submission primary now, and check for pending submissions through that
account's own Submission view; `draft_send` refuses `SubmissionUnavailable`
when the account has none. A handle naming no reachable account is a local
`NotFound(Draft)` before any request. Every draft door refuses an Email
carrying `$bifrost-held`, even one some writer added `$draft` to: an Outlook
user changes a scheduled message by cancelling or rescheduling it.

A draft create or update with an identity and an omitted From resolves the
identity and saves its concrete address as From, refusing a wildcard, which
names no From. An explicit From, a clear included, takes precedence. The
identity is resolved on the caller's patch before any merge, so a stored From
never masks the identity asked for.

References entries on `send_message`, `draft_create` and `draft_update` are
held to the shared entry rule (`bifrost_types::message_id`, described under
the renderer in `reference/mime.md`): an entry that is not one id in the
CFWS-free spelling the shared reader yields is `InvalidArgument` field
`references` before any read, upload or write, since the server renders the
array into one header and a dropped entry would turn an edit into a clear.
Each entry loses exactly one optional bracket pair (`reference_id`) for the
bare-id property, which for an id with an `@` is the RFC 8621 `asMessageIds`
form (a legacy id with no `@` is outside that grammar and left to the
server); a header-only splice writes the entries through
`bifrost_mime::write_references`. An empty list is the clear. Hydration and
inventory keep the server's spelling of `references` but drop an entry the
rule refuses, so a reopened draft's list always saves again.

### Attachments

`attachment_upload` stores bytes in the account selected for draft editing
(Submission when present, else Mail) and returns an opaque handle with the
blob id and its source account; it keeps blob id and MIME type, not the
uploaded filename. Blob ids are account-scoped, so a send to another account
uses `Blob/copy` and the destination id before building the Email body.

- A handle without a source account is refused, since its owner cannot be
  established.
- A handle whose source account the live session no longer holds is a local
  `NotFound(Account)` with `AbsenceEvidence::Local`, checked before the
  same-account fast path and any `Blob/copy`.
- `Account::upload` refuses an answer naming another `accountId`
  (`ResponseAccountMismatch`), so no blob ref, handle or inline part ever has
  another account's blob id.
- The raw-send blob upload leaves only unreferenced server-collected storage
  before the set, so it needs no partial-commit producer.

### draft_discard

`draft_discard` (`pim/drafts.rs`) destroys only an Email it has just proved
to be an unsent draft. It reads `id` and `keywords`, refuses
`Unsupported(RequestShape)` scoped to the message when `$draft` is gone or
(where the account has a Submission view) a pending or final submission names
it, and destroys under `ifInState` set to that read's state. A `stateMismatch`
re-runs the read and checks, up to three attempts, then surfaces as
`ConcurrencyConflict`. An Email the read confirms gone is success, as a
destroy's `notFound` is. An Outlook user discarding a stale handle expects
never to lose the sent message or the Email a pending schedule needs.
`ifInState` covers Email state only, so a submission created after the query
without moving Email state is not seen, and a purged `final` submission makes
an empty query no proof the Email was never sent.

## Draft update is a replacement Email

RFC 8621 section 4.6 lets a client change only `keywords` and `mailboxIds`
on a stored Email, so `draft_update` (`sync/pim/draft_update.rs`, pure edits
in `sync/pim/draft_edit.rs`) saves an edit as a new Email and retires the old
one. It returns `DraftUpdated`: the replacement's handle, what became of the
original (`OriginalDraft`), and whether the server stored what was written.
The consumer adopts the returned handle before it saves, sends or discards
again: JMAP ids are server-assigned and bifrost holds no durable id map, so
the replacement's id can reach the consumer only through the return value.
Graph and Gmail edit in place and return the same handle.

### Read and check

The flow reads the stored draft and the Email state, then refuses a message
that has lost `$draft` or that a pending (a scheduled send: cancel or
reschedule it) or final (already sent) `EmailSubmission` references. A
canceled submission leaves the draft editable. An empty patch stops here and
returns the same handle, proving it a live, editable draft.

### Write the replacement

The replacement has the stored mailboxes, the stored keywords except the
[reserved ones](#reserved-keywords), a fresh Message-ID
(one per call, kept across re-reads: a refused write created nothing and every
re-read reads the same Email, whose From is immutable) and `receivedAt` set to
the save time, guarded by `ifInState` of the read state.

- A header-only patch splices the stored raw message's top-level header
  block (`bifrost_mime::splice_headers`) and `Email/import`s it, keeping every
  body octet, and reuses its spliced upload for the same source blob. A splice requires a nonempty
  source `blobId` before staging cleanup, so a save that fails for missing
  source content leaves the staging copy intact.
- A body or attachment patch rebuilds the body tree through `Email/set`,
  carrying untouched parts by blob with their own header fields.
- Both writers drop the same stored fields, such as a DKIM signature, and treat
  `Sender` and a receipt request alike when From changes or is cleared
  (`bifrost_mime::FieldEdit`, "Fields a save drops" in `reference/mime.md`).
- The Message-ID domain comes from a single usable author in the patched
  From, or the one raw From field. Repeated From fields, several authors, a
  cleared From or no usable domain yield `localhost`, so an unrelated edit
  keeps the From fields without attributing the Message-ID to one of them.

Only a body with one reading is rebuilt: a plain leaf, an HTML leaf or a
two-branch `multipart/alternative`, optionally the first child of a
`multipart/mixed` whose other children are attachments (an attachment
disposition, or a non-text leaf with a Content-ID or filename). A nested
multipart with any field beyond its boundary and transfer encoding, an
unknown transfer encoding or an ambiguous leaf refuses before any write: an
enterprise user who changed one part expects the rest exactly as left. A
rebuilt multipart's preamble and epilogue are not kept, because JMAP does not
expose them. A carried leaf that becomes the root keeps only its Content-*
fields, so no field is stated twice (RFC 8621 section 4.6); a nested leaf with
fields of its own is kept inside a one-child `multipart/mixed`.

### Attachment and inline-part rules

A full attachment list (`attachments_inline`) replaces the visible
attachments (an attachment disposition, or unnamed) but keeps every named
inline resource (Content-ID or Content-Location): no reading of the HTML or
its stylesheets can prove such a resource unused, and a stale hidden image is
harmless where a broken one is not. A part with an explicit attachment
disposition follows the list even when the HTML uses it: an Outlook user who
removes an attachment expects it not sent.

- A new part with the same Content-ID supersedes the stored one, which goes
  or stays under its Content-Location alone, so one part answers each `cid:`
  reference. Two new parts claiming one Content-ID are refused.
- A named inline resource is removed by naming its stored occurrence in
  `DraftEdit::remove_parts`. The reference is the `AttachmentPart` a Full
  hydration lists in `Message::draft_parts`: the part's `partId` bound to the
  qualified Email id and witnessed by its blob id and header fields in order.
  A content key cannot stand in: identical bytes share a blob id on
  content-addressed servers, and location-only parts have no Content-ID.
- `draft_parts` comes from the same classifier and body properties the
  editor reads, so a reference is issued exactly where the writer accepts
  it, and only on a `$draft` Email whose every leaf has a part id unique
  across the tree. It is separate from `Message::attachments`.
- A reference naming another Email or version, no part, a body leaf, a part
  whose blob or headers differ, or one part twice refuses the whole edit.
- Removals apply first, then the full-list and Content-ID rules.

The body plan and removal checks run after each read and eligibility check.
The attachment preflight decodes uploaded handles and checks their source
accounts before staging cleanup or any upload, so a stale attachment
selection fails without changing the staging Emails; a handle that cannot be
decoded or routed is still refused only at upload time, after cleanup.
Cross-account `Blob/copy` runs after cleanup with a live route check. A
`stateMismatch` re-reads and re-checks within the attempt limit; the new body
plan reuses the transferred blobs, and each import uses the latest Email
state, keywords and mailboxes after checking eligibility again.

### Retire the original

The original is retired only when the replacement is identified, distinct
from the original, and stored as written (an import whose answered `blobId`
differs was repaired by the server, RFC 8621 section 4.8, and is reported with
`stored_as_written: false`). The destroy is guarded by the state the write
produced and never retried: a mismatch reads whether the original survives and
reports it, because a stale copy in Drafts is better than deleting what
another client just saved.

Both writers add a fresh reserved keyword to the replacement in the create
request. JMAP hides it from public flags and omits it from later
replacements. An Outlook user expects to find the saved copy even if the
server rewrote the Message-ID. Where you find the keyword depends on the
save outcome.

- If the write may have succeeded, the error has a `Blocking` uncertain
  `Created` record with the original draft as `Source` and the keyword in
  `TargetCorrelation::JmapKeyword`.
- If the server acknowledged the save without a usable replacement id,
  `DraftUpdated::recovery_keyword` contains the keyword. This includes an
  answer that repeats the original id. Keep the original and never replay
  the edit, even if the search finds nothing.

Search for the keyword with `search_messages` and `SearchFilter::Labeled`.
For a shared account, combine it with an `In` filter naming an owner-qualified
mailbox that contains the draft. JMAP translates the label to the exact
`hasKeyword` filter (RFC 8621 section 4.4.1). A match identifies a candidate
only and never authorizes deleting the original. A miss leaves the replay
gate for an uncertain write in force. Keyword retention through server repair
is unverified against a live server.

Both write legs narrow their errors to
non-idempotent, while `DraftUpdate` stays idempotent in the operation table
for Graph and Gmail. Whether a leg may have landed is the shared write-leg
classifier's call: a throttled create is a plain retryable failure, a
throttled destroy is `OriginalDraft::Retained`. A cleanup failure never fails
the call; `Retained` or `Unconfirmed` carries the evidence.

The pending-submission check and the guarded write cover two object types with
no joint precondition, so a submission created between them is not seen. Two
concurrent saves of one version can each leave a replacement; both survive,
so no version is lost.

## Scheduled sends

Scheduled send uses RFC 8621 and RFC 4865 FUTURERELEASE. When
`SendRequest::scheduled` is `Some(t)`, the boundary validates `t` against
`max_delayed_send` through the checked timestamp boundary (an unrepresentable
instant is `Request(Malformed)`), forces an envelope, and stamps `holduntil`
(RFC 3339) as a `mailFrom` parameter. A scheduled send returns the
EmailSubmission id as `SubmissionRef::Scheduled(ScheduledSendHandle)`, the
only type `cancel_scheduled_send` and `reschedule_send` accept;
`reschedule_send` returns the replacement's handle.

Handles route to the Submission account that minted them: the Submission
primary or any session account the live session lists with Submission, with or
without Mail; a slot cached at open is not enough. Neither door is gated by
`scheduled_send`, which describes scheduling a new send through the primary:
an Outlook user whose window was closed after queueing still expects to
cancel. Reschedule refuses `Unsupported(ScheduledSendUnavailable)` only when
the owner's own window is zero, and bounds the replacement by the owner's
`maxDelayedSend` from the live session. A handle naming no reachable account
is a local `NotFound(Message)` scoped to the Submission. A send scheduled
under an unqualified handle cannot be cancelled or rescheduled with it;
`scheduled_sends_list` re-keys it.

### Cancel

`cancel_scheduled_send` sets `undoStatus: canceled`, added with `call_as` so a
refresh that withdrew Submission keeps it off the wire. On an owner serving
Mail it first reads the row and its Email; a pending schedule takes the
guarded path below, and any other cancel (row not pending, Email gone, no
Mail, a failed read, a state that kept moving) is a plain, unguarded update.
The row is read again in the same request, just before it. If it was pending
at the very state the update started from, this cancel stopped the message,
and its Email is [returned to Drafts](#cancelling-without-a-claim) after all.
A correlated `updated` is success, including an already-canceled submission the
server accepts. Per-id refusals are scoped `ErrorScope::Submission`
(`withdraw_answer_error`), and the reschedule's cancel leg classifies them
the same way:

| Refusal | Outcome |
|---|---|
| `notFound` | `NotFound(Message)`, `AbsenceEvidence::Local`: the server no longer holds the schedule |
| `cannotUnsend` | Terminal `Request(PreconditionFailed)`: too late to cancel, not a vanished message |

### Reschedule

`reschedule_send` reads the submission and correlates the answer to the
requested id; an unrelated, silent, duplicated or contradictory answer
refuses before any write (a declared miss is `NotFound`). The preflight reads
wrote nothing, so their failures retry even though `RescheduleSend` is not
idempotent.

- A row without `identityId` or envelope recipients, or with a missing or
  unknown status, is refused as malformed rather than canceled into a
  replacement that could not repeat it.
- Only a pending row is rescheduled. `final` and `canceled` (typically by a
  concurrent reschedule holding the replacement) are `NotFound(Message)`
  scoped to the Submission with `AbsenceEvidence::Local`: RFC 8621 keeps the
  submission and Email lifetimes apart.
- A pending submission whose linked Email is confirmed missing is refused
  `Unsupported(RescheduleSend)` with `RequestShape` before any write: the
  message will still go out as scheduled and can be cancelled, but JMAP keeps
  no copy outside its Email, so nothing can be resubmitted. A `NotFound` would
  tell an enterprise user a pending send is gone.
- The new instant is validated before the cancel, preserving the existing
  schedule when the replacement cannot be represented, and rechecked before
  each cancel dispatch, never after a confirmed cancel: an Outlook user who
  loses a second to the network expects the message to go out, not to find it
  silently unscheduled.

An Outlook user expects a failed time change to leave the original queued.
Before claiming the Email, the preflight reads the state for the guarded
cancel, then queries the Email's pending and final submissions. The first
page and total must show the target alone. Another submission, even an earlier
final send of the same Email, means `Request(PreconditionFailed)` with no
cancel. The replacement would refuse it as a rival.

The Email is [claimed](#claims-on-a-schedules-email) before the cancel, and a
server that refuses the claim leaves the schedule as it was. The cancel has
`ifInState` set to the state of the last submission read, so of two concurrent
reschedules only the first cancel lands; the loser re-runs the preflight, sees
`canceled` and refuses instead of creating a second replacement. Up to three guarded attempts absorb unrelated traffic, then the
mismatch surfaces as `ConcurrencyConflict`.

The replacement repeats the original `identityId`, `emailId`, every `rcptTo`
with its parameters, and the `mailFrom` parameters except `HOLDFOR`,
`HOLDUNTIL` and `ENVID` (case-insensitive; ENVID may be the server's id for
the old transaction), then sets the new `holduntil`: an Outlook user moving a
send time expects the same sender and delivery options. Once the old
submission is canceled, nothing stops another door submitting the same Email,
so the replacement is never unguarded: each attempt queries for a pending or
final submission naming the Email, then creates under `ifInState` with a state
read no later than that query (the cancel's `newState` first, a fresh read
after a `stateMismatch`), under a claim of its own. A rival found is terminal `Request(PreconditionFailed)`
with a record of the committed `Cancelled` step and an unapplied replacement:
the message goes out once, through the other send. Three attempts absorb
churn, and exhausting them surfaces the `stateMismatch` with the same record.
An unguarded fallback would risk a duplicate sent to customers, which cannot
be taken back. A relay that discards a submission once relayed can hide a
rival immediate send.

| Cancel or replacement outcome | Result |
|---|---|
| Cancel refused (proven) | Plain leaf; no replacement can be live |
| Cancel uncertain (unanswered, contradicted, undecodable, wire failure neither `Unsent` nor proven refusal) | Leaf with a lone uncertain `Blocking` `Cancelled` primary, no replacement, projecting `[CheckTarget]` |
| Replacement fails after a confirmed cancel | Leaf with a `Blocking` `Cancelled` step and the replacement Submitted primary |
| A read or claim before the replacement fails | Leaf with the committed `Cancelled` step and no replacement leg |
| Replacement refused, terminal | Stays terminal |
| Replacement refused, retryable | Protected `PartialCommit` reconciliation |
| Replacement uncertain | Requires observation with `CheckTarget` and `ObserveOnly` |

## Held schedules

A send that declined its Sent copy keeps its Email until it resolves, so an
Outlook user can stop it, or move a scheduled one, whether or not they keep a
copy. The Email is held (`held_send`): in Drafts, without `$draft`, with the
fixed keyword `$bifrost-held` and a digest keyword
`$bifrost-hold-<digest>[-<carrier>]`. A held schedule stays held while its
send time moves. The digest is the SHA-256 of the Drafts mailbox id and
something immutable of the Email:

| Email | Held by | Digest over |
|---|---|---|
| Created by `send_message` | The create | Its Message-ID, the caller's or a minted one |
| A restamped draft's staging Email | The import | Its minted Message-ID |
| Imported by `send_raw_message` | The import | The blob it is imported from |
| A stored draft | The submission's `onSuccessUpdateEmail` (Drafts on, `$draft` off) | Its Email id |

The carrier names the submission that carries the message, as evidence for the
[sweep](#recovery-sweep):

| Carrier | Meaning |
|---|---|
| 16 hex digits | The [`hint`](#claims-on-a-schedules-email) of the submission |
| `accepted` | A submission was accepted, and which one carries the message is not known. What a claim leaves when it ends without a name, since a claim is only put on an Email with a pending submission |
| None | Unknown: a send that answered nothing, or a hold of bifrost 0.2 |

Only an answer that named the submission writes its hint: that of the send or
of the reschedule. A submission found by a query is not proven to be the
carrier, however alone it is and whenever it is due. The server may have
dropped the right one, and any client can submit the Email again. An Outlook
user who has to take back a message themselves is better off than one who is
offered a sent message as a draft.

So no Email is created with a carrier. The door adds it after acceptance, for
an immediate and a scheduled send alike. It reads the Email, then the
submission, and writes under the state of the first read, the order
[claims](#claim-rules) use. A submission found canceled is named only if
nothing moved the Email state since the create or import of an Email the
request made, or since the read of a stored draft, but the submission's own
patch. The same write holds, under its id, an
Email whose hold patch was refused, or whose import the server repaired into
another blob. If that write fails too, `SendReceipt::staging` says so. The
draft doors refuse such a draft while a submission names it, a cancel leaves
it an editable draft, and once sent it stays in Drafts for the user to remove.

An Email counts as held only while its single Message-ID, its blob or its own
id reproduces the digest (in its own keyword or in a claim) with one of its
mailboxes, `$bifrost-held` is present, and (for the removing sweep only)
`$draft` is absent; a copied keyword or an
Email moved out of Drafts no longer verifies, while one also filed elsewhere
does. A created hold's digest is a consistency check, not bound to the
server-assigned id: binding it needs a write after the create, which opens a
held-but-unverifiable window or splits the create-and-submit request. A
same-mailbox copy with the same Message-ID, or the same blob, that keeps the markers and that another
client then submits and leaves in Drafts therefore satisfies the sweep and is
destroyed.

## Filed schedules

A filed schedule is one whose Email moved to Sent when the submission was
created. It has no hold keyword, so only its pending submission and a claim
protect it from the generic doors.

One cancelled in another mail client stays in Sent, and no sweep looks for it.
Nothing says that bifrost filed it. A message in Sent beside only a canceled
submission is also what a reschedule by any client leaves on a server that
drops completed submissions, and taking that one out of Sent would invite a
second send. An Outlook user expects the client in which they cancelled to
show where the message went, and it lies in Sent for that client to move. Only
bifrost knows a hold, so a held Email is different.

## Claims on a schedule's Email

An Outlook user expects a withdrawn scheduled message back in Drafts as one
editable draft, and a message whose send time is moving to stay a scheduled
send that the other doors refuse. JMAP reschedules by cancel-then-create, has
no guard spanning EmailSubmission and Email, and leaves a moment in which no
pending row names the Email. So the cancel door and the reschedule claim the
Email first, with one protocol for held and filed schedules
(`schedule_claim`). A claim is a keyword naming its phase and a random 64-bit
generation:

| Phase | Keyword | Meaning |
|---|---|---|
| Withdrawing | `$bifrost-withdrawing-<generation>-<hint>-<unix seconds>` | A reschedule is about to cancel the submission |
| Cancelling | `$bifrost-cancelling-<generation>-<hint>-<unix seconds>` | The cancel door is about to |
| Withdrawn | `$bifrost-withdrawn-<generation>` | It was canceled, and nothing of this generation can still be sent |
| Dispatching | `$bifrost-dispatching-<generation>` | One replacement create of this generation may still land |

`hint` is the first 16 hex digits of the SHA-256 of the submission id, since
ids are case-sensitive and servers lowercase keywords. On a filed Email the
claim stands beside `$bifrost-rescheduling`, which recovery finds with
`hasKeyword`. On a held Email it replaces the digest keyword and ends in
`-<digest>`, so claiming never adds to the keywords of the Email and the hold
stays verifiable. bifrost 0.2 left `$bifrost-withdrawn-<generation>-<unix
seconds>` beside the digest; it is still recovered, an hour after its time.

### Claim rules

- Every change to a claim is an `Email/set` under the exact state of a read
  showing the claim it replaces, never an `onSuccessUpdateEmail`, which the
  server runs as a separate write with no such guard.
- A claim is installed under an Email read that is older than a read showing
  the submission pending, and the cancel is guarded by the state of that last
  read. So a claim never overwrites that of a caller who canceled the
  submission first.
- A generation dispatches at most once. Each replacement attempt reads the
  submission state, proves that no pending or final submission names the
  Email, swaps to a new dispatching generation, then creates under that state.
  A submission found beside a dispatching claim is that replacement, or it
  moved the state the create is guarded by, so the create is settled either
  way.
- An accepted replacement is followed by an exact-state release of its claim.
- A claim takes the [carrier](#held-schedules) off a held Email, and off the
  [accepted marker](#proof-of-an-earlier-send) of a filed one. Ending it names
  the acknowledged replacement, or an original found final. Any other end
  writes that a submission was accepted. A hold that does not verify where the
  Email is now loses its carrier with any change of a claim.
- A claim whose cancel was refused names its target only if the Email did
  before. Another client may have sent the Email again, or moved the schedule,
  and no cancel then says that the message never went out.
- A caller whose cancel is proven not applied releases its claim once the
  submission reads pending or final, unless it took the claim from a
  withdrawing or cancelling one. That worker's cancel may still land, and the
  claim is then all that says the withdrawal has to be finished. Such a claim
  stays for the next cancel, for a reschedule an hour later, or for recovery.

| Door | May take over, while its own submission is pending |
|---|---|
| Cancel | A withdrawing or cancelling claim naming the same submission; any withdrawn or dispatching one |
| Reschedule | The same, but a dated claim only once it is an hour old. A younger one refuses, with the schedule unchanged |

An unreadable keyword set, or markers that are not exactly one readable claim,
refuse a reschedule and leave a cancel without a claim. A claim installed
before the late hold patch of a stored draft stands beside both the hold and
`$bifrost-rescheduling`, and stays its worker's.

### Finishing a withdrawal

The cancel door, a reschedule none of whose creates can have been applied, and
recovery finish a withdrawal the same way, each step under a fresh read:

1. The claim becomes withdrawn, so the server may purge the canceled
   submission without losing the draft.
2. A pending or final submission naming the Email releases the claim: the
   message belongs to that schedule. A failed query keeps the claim.
3. A filed Email that is not a member of the Sent-role mailbox, or already has
   `$draft`, is released where it is. Placement is a heuristic, not
   provenance: a client resubmitting an old Sent message whose first
   submission was purged gets it back as a draft, and schedules other clients
   filed have no provenance. A staging Email released this way loses its tie to
   the draft behind it, which may be sent again. A staging Email still in
   Drafts that names its source goes on to the next step, including one from
   an immediate send whose move to Sent failed.
4. The draft [behind a restamped payload](#the-draft-behind-a-payload) is
   retired.
5. One write puts `$draft` on, moves a filed Email from Sent to Drafts by
   dotted paths, and takes off every keyword of the hold, the claim and the
   staged send: the Email is an ordinary draft again.

The receipt reports the withdrawal and, separately, what became of the draft.
A claim that could not be finished stays for the
[recovery sweep](#recovery-sweep) and is reported `Unconfirmed`. The exception
is a dispatching claim whose first step the server refused: if a later step
fails too, the claim still reads as a dispatch nobody can vouch for.

### The draft behind a payload

A restamped payload and the draft it replaced are one message. The draft is
normally retired when the send is accepted. When that failed, whoever restores
or removes the payload retires it first, on proof that the payload was
submitted, under the Email state that proof was read at. An import whose
submission never landed says nothing about its draft and never touches it.

A restamped payload names its draft in
`$bifrost-source-<draft check>-<hex of the draft id>`, with the check of
[Proof of an earlier send](#proof-of-an-earlier-send).
The name counts only when it is the single one, does not name the payload
itself, reproduces the single linkage keyword, which binds it to the account,
and no other marker states another check. Whoever finds an Email under the id
compares its message with the check. If it is another message, the draft is not
in this account any more: that Email is left alone, and nothing is behind the
payload. A named draft is retired wherever it is filed by then. One that cannot be retired leaves the
payload claimed, and until the sweep succeeds both Emails refuse to be sent.

A link that proves no draft (a payload of bifrost 0.2, a copy, contradicting
keywords) retires none. A withdrawn payload is returned all the same, because
an extra draft costs the user less than a lost or a stuck one. A sent hold is
kept, because its link is what stops a surviving draft from being sent again.

### Cancelling without a claim

Stopping the send comes first, so a cancel whose claim the server refuses
still goes out. The Email is restored after it only where no other door can
have acted on the message in between: it has no draft behind it, or that draft
was retired before the cancel, while the pending submission still proved the
send. Otherwise a repeated `draft_send` of that draft could submit the message
again, so the payload stays as it is and the receipt says `Unconfirmed`. A
held one is finished by the sweep. A filed one has nothing a sweep could find,
so it stays in Sent, as it does when the client dies after such a cancel.

A cancel that could not read the schedule first, but [proved](#cancel) that it
stopped the message, claims the Email as withdrawn afterwards and finishes it
the same way. It takes only an Email nobody claims, and a hold only if its
carrier can be the canceled submission. A
[restamped payload](#the-draft-behind-a-payload) is returned only when its
draft cannot have been sent again since. The EmailSubmission state must still
be the one the cancel produced, and neither the draft nor another staging Email
linked to its id may exist. If the draft survives, the user has the message there,
and a filed payload stays in Sent. Where that claim is refused, the Email
is returned if no draft is behind it. One accepted gap: a filed Email that
other clients returned, sent again and saw purged between the cancel and that
read would be returned once more.

### Abandoning a claim

An Outlook user needs control of a message even when its provider no longer
has the evidence automatic recovery needs. `abandon_scheduled_send_claim`
takes the account-qualified Email id and writes under the read's Email state.
The caller offers it after the user accepts that the message may already have
been delivered or may still go out, so that sending it again can deliver it
twice.

| Email | Effect | `AbandonedClaim` |
|---|---|---|
| Filed, with one claim | The claim keywords go, and it keeps its place. With a withdrawn claim a staging Email also loses its tie to the draft | `Released` |
| Held, or with a hold that does not verify, and a pending or final submission names it | Any claim goes, and it stays held for that send | `Released`, or `Nothing` without a claim |
| The same, and none does | An ordinary draft in Drafts, claimed or not | `ReturnedToDrafts` |
| Any other | None | `Nothing` |

For a filed Email a pending submission still protects it through the generic
submission check, a released pre-withdrawal claim no longer blocks a fresh
reschedule, and releasing a withdrawal gives up the outstanding draft
restoration. A held one would be refused by every door without its claim too,
hence the draft. `ReturnedToDrafts` reports that write and nothing more: a
replacement still in flight can land after it, and the draft doors then refuse
the Email until that send is cancelled.

An Outlook user taking back a hold or abandoning a withdrawal expects
another device's outbox to respect that decision. Before removing the link,
the client retires the [draft behind a payload](#the-draft-behind-a-payload)
under the exact Email state it read. A filed withdrawal proves submission.
For a hold the proof is an accepted marker, a carrier, a claim with the
verified hold digest or a listed cancellation. The client reads the Email
again after retiring the draft, including after a lost write answer. For a
hold it also checks for other submissions again. If retirement fails, the
call fails and leaves the link intact.

The client leaves the original draft alone if it cannot verify the source
or prove submission. The request that imported the staging Email may still
remove that Email after a refusal. If the server lost all evidence of acceptance, the
[replay limits](#proof-of-an-earlier-send) apply.

## Pending or final

The status a server filters `EmailSubmission/query` by need not be the one
`EmailSubmission/get` answers. Stalwart 0.14.0 and 0.15.5 store `final` when
they accept a message, a scheduled one included. Their query compares that,
while their get says `pending` for as long as the message is in the queue.
Both are right about `canceled`. So a query for pending submissions can miss a
waiting schedule, and a query for final ones can find it. One for either of the
two is reliable, and the rows tell them apart:

| Decision | Evidence |
|---|---|
| Removing the Email of a declined send (`held_send::standing`) | Every pending or final submission naming it reads `final` in its row |
| A generic move, membership change or destroy (`mail_set`) | No such submission reads `pending`; none may be unreadable |
| Whether any live submission names an Email (draft doors, claims, rivals) | The query for either, without rows |

Another client can submit the Email again while the rows are read. The first
two decisions therefore ask the query again afterwards, and act only when it
lists the same submissions, completely. The generic doors ask by `emailIds`
alone on a server that answers `unsupportedFilter`, and ask about half as many
Emails at a time when one page cannot list all submissions. A single Email
with more pending and final submissions than one page holds is refused.

## Listing scheduled sends

`scheduled_sends_list` (`pim/scheduled.rs`) walks every session account with
Submission, by the handle doors' owner rule. The door is unflagged (no
`PimMethodSupport` field), and `SyncEngine::scheduled_sends_list` forwards it.

- Per owner, an `EmailSubmission/query` for `undoStatus: pending` pages under
  one pinned `queryState` until `total` or an empty page. A moved state is
  `ConcurrencyConflict`; a page served from another position, an empty page
  short of `total`, or a repeated id fails that owner's walk.
- `EmailSubmission/get` follows in `maxObjectsInGet` chunks. A row read back
  `final`, `canceled` or `notFound` left the queue between the calls and is
  not listed; a row with no readable status stays.
- A second walk, over submissions with a `sendAt` from five days ago on, finds
  the queued ones a [stored status](#pending-or-final) hides from the first.
  Only a row that reads `pending` adds one. Where it fails, the sends of the
  first walk are listed and the owner is a skipped scope as well. A server that
  answers `unsupportedFilter` to it has none. On a server that stores `final`,
  a message its relay still retries more than five days after it was due is
  not listed. Protection and removal do not read the listing.
- `pending` is RFC 8621's "may be possible to cancel", so an immediate send
  still being handed off can be listed and its cancel refused; `send_at`
  tells it apart.
- Each item has the owner-qualified handle, the `emailId` the submission
  reports (owner-qualified, possibly naming an Email since destroyed) and
  `sendAt` in whole seconds.
- An owner whose queue cannot be read is a `skipped_scopes` entry scoped
  `ErrorScope::Owner`, so an unreachable delegate never hides the user's own
  queue nor reads as empty. It can stand beside sends of the same owner, when
  more may be queued. Only a call where no owner could be read is
  `Err`, and a session with no Submission account refuses
  `Unsupported(SubmissionUnavailable)`.

### Recovery sweep

`Account::settle_sends` sweeps the held Emails and the claimed filed ones of
every owner. bifrost-sync calls it soon after attach and after each send,
cancel or reschedule, and on a timer
([Settling accepted sends](../sync/lifecycle.md#settling-accepted-sends)): an
Outlook user expects a sent message to leave Drafts without opening the
outbox. A push would not do, since Stalwart works out that a message left its
queue only when asked. No owner with Submission is `Ok`, because the session
can gain one.

- A pass visits as many Emails of each walk as there are when it starts,
  wrapping at the end. Concurrent changes can shift rows past it until the next
  pass.
- Positions are kept per owner and walk for the life of the connection and
  moved before the work on an Email starts, so a pass that is dropped is
  followed by the rest and not by the same Emails. The next pass starts with
  the walk after the one that was cut short.
- A transport, server or authentication failure ends the walk it hits and is
  returned. One that asks to wait ends the pass, also when the step it hit
  reports only an outcome such as `Unconfirmed` (`schedule_claim::Lost`). A
  refusal about one Email is skipped, and so is an owner whose server cannot
  run the query.

`scheduled_sends_list` sweeps too, for a consumer without the engine: one
window of 64 Emails of each walk of each readable owner, never waiting for a
pass that is running, and none after the server asked to wait. Its failures
never reach the listing.

| Email state | Sweep action |
|---|---|
| Withdrawn claim | [Finished](#finishing-a-withdrawal) |
| Cancelling claim, or a withdrawing one older than an hour (client clock), whose submission is found by its hint in the complete list of those naming the Email | Finished when canceled, released when final. The user cancelled or moved that very submission here, so this holds whichever carrier the Email named |
| Dispatching claim beside a pending or final submission | Released |
| Unclaimed verified hold whose named [carrier](#held-schedules) is canceled, and no pending or final submission | Claimed as withdrawn, then finished |
| Unclaimed verified hold without `$draft`, a final submission and no [queued](#pending-or-final) one | Destroyed under the exact Email state (final read first) when Drafts alone contains it, else taken out of Drafts and released. The draft behind it is retired first, and when it cannot be the hold stays |
| Any other claim, or conflicting markers | Left |
| Unclaimed hold that names no carrier, or one the server no longer lists | Left in Drafts for [the user](#abandoning-a-claim), whatever canceled submission names it. After a reschedule whose replacement went out and was purged, that is what remains |
| Sent Email whose final submission was purged first, or still pending | Left |

The one-hour lease gives the reschedule worker time to finish. A provider
can purge evidence of a dispatched submission, so the sweep cannot assume
absence in the cases it leaves. A non-bifrost client submitting between the
last submission read and the guarded Email write is outside the fence, since
JMAP has no guard spanning both types. So is one that moves a schedule of bifrost by
canceling its submission and creating another. When the server drops that other
one first, the canceled one reads like a plain cancel, and the sweep returns a
message that went out. Automatic recovery depends on the
server retaining the final or canceled submission until it can be observed.
Stalwart 0.15.5 by default purges one three days after its send time, and
0.16.27 no longer lists it. An app that is not running between the send and
then leaves the Email in Drafts for [the user](#abandoning-a-claim), since
nothing says any more whether it went out. The
`SendRequest::scheduled` contract in bifrost-types states this for JMAP.

## Reserved keywords

The `$bifrost-` keyword namespace is reserved. A marker in it states a fact
about the Email it is on, so no Email written in another's place inherits one
(`mail_set::inherited_keywords`). A caller flag write naming it
(`update_flags` in any `FlagOp` shape, versioned or not, and `set_keyword`,
matched case-insensitively) is refused `Unsupported` with
`UnsupportedReason::FlagOperation` before any request. The public flag views
(hydrated `Message::flags`, flags-only hydration, the inventory flags hash)
leave the namespace out, so a client that reads flags, edits one and writes
the set back never trips the refusal, and a marker never shows as a user flag
change.
