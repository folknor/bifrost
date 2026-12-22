# Audit - what is left of the plan audits, December 2026

Five audits compared bifrost with the owner's original plans
(`notes/historic/original-*.md`), and a sixth document reviewed them. This file
replaces all six. Five scouts rechecked every claim against the code at
47e7883a on 2026-12-22; what was resolved or wrong is not repeated here.

Everything below comes from reading code and history. Nothing was run, so a
"live defect" is one whose code path was traced, not one a test has shown.

- **Part 1** holds work items that need no ruling.
- **Part 2** holds questions only the owner can answer.
- **Part 3** lists every known departure from the plans that the owner has not
  ruled on. An agent's written argument is recorded as an argument, not as a
  decision.

Rules, as in the other findings documents:

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against or verified incorrect owes a comment at the
   code sites it names, and in the relevant `reference/` page where it touches
   a documented contract, before it is removed.
4. Finding IDs are never written into the code or into durable documents.
5. A Part 3 row is removed when the owner accepts the departure, with the
   ruling recorded at the code or in `reference/` as the owner's, or when the
   plan's behaviour has been restored.
6. Once all entries are resolved, the file gets deleted.

---

## Part 1 - Work items

### Defects

#### AUD-122 - Short sessions with a failing backfill never get their sweep

**Latent. Small. `sync`.** A sweep waits while its scope's backfill is
unfinished and got further in the last ten minutes (`BackfillTurn` in
`crates/sync/src/cursor/coverage.rs`). If the backfill fails every time and the
account is never attached for ten minutes, the repair stays owed, so mail
deleted elsewhere stays visible. A Gmail sweep now takes about a minute, so for
Gmail the sweep could go first, if the consumer lets the backfill fill in the
objects it created without content. It would then have to be told which objects
the backfill is going to deliver, or it reads each one by itself.

#### AUD-123 - A sweep that is not Gmail's still reads every entry again

**Limit, not a defect. Medium. `jmap`, `imap`, `graph`.** Only Gmail lists
without reading. JMAP, IMAP and Graph sweeps fetch entries by the page, start
over after an interruption, and for one object they cannot represent stay
incomplete for good, retried after as long as they ran, up to an hour. New mail
arrives meanwhile. All three could yield `InventoryEvent::Listed`: JMAP
`Email/get` with ids, mailboxes and keywords, IMAP `UID FETCH (UID FLAGS)`,
Graph a delta query with a smaller `$select`. Measure first whether the time
matters.

#### AUD-124 - Gmail label changes do not say that flags changed

**Suspected. Small. `google`, consumer contract.** `changes_from_history` in
`crates/google/src/account/changes.rs` reports a label change as a
`ScopeChange` only. Gmail flags are labels (`\Seen` is the absence of
`UNREAD`), so a consumer that applies the membership and keeps hydrated flags
shows a message read elsewhere as unread for good. Either the changes stream
adds an `Updated` for labels that carry a flag, or the contract says that a
Gmail label change invalidates flags. Check what ratatoskr does. A message
added to history without its labels has the same gap: `Created` arrives with no
membership rows and nothing says they are missing.

#### AUD-125 - An interrupted live drive can leave deleted mail visible for good

**Live defect. Medium. `sync`, every snapshot-diff provider. Traced, not run.
Older than the sweeps' overlap with live changes.** A drive publishes pages of
arrivals without a checkpoint, the consumer applies them, and a pause or a
provider error ends the drive before its checkpoint. If one of those messages
is deleted before the next drive, that drive starts from a baseline that never
held it, finds nothing to remove, and its acknowledged checkpoint certifies the
earlier pages. No receiver left and nothing was sent unread, so no delivery gap
is raised and no sweep is owed. IMAP is exposed in every strategy, with 128
changes or more in one pass. JMAP can be too: a server may leave an object
created and destroyed between two states out of the delta. Owe the scope a sweep
when a drive that published changes ends without its checkpoint, or stage such
pages until the checkpoint is ready.

#### AUD-126 - CalDAV stores an event under a sync token that never held it

**Live defect. Small. `caldav`, `dav-core`. Traced, not run. Not new.** A REPORT
that returns an event beside a refused sibling makes `changes_from_cursor`
(`crates/caldav/src/account.rs`) keep the old token but add the event to the
snapshot it checkpoints. If the event is then deleted, the next REPORT from that
token need not mention it, and it stays in the calendar for good. The first poll
that gains a token has the same gap, since it samples the token before the
listing; the repair walk brackets its listing for that reason. While the token
stays behind, compare the snapshot with a full listing, or keep events the token
does not cover marked until one confirms them.

#### AUD-127 - An IMAP sweep of a large folder can fail every time

**Suspected. Medium. `imap`. Traced, not run. Not new.** A sweep that gives its
session back cannot continue (`WalkSession::ensure` in
`crates/imap/src/account/inventory.rs`), and it gives it back whenever the
64-page channel is full or a user opens a message on an exhausted pool. A folder
with more than one band of 65,536 UIDs can hit that in every attempt, so its
repair stays owed. With a MODSEQ the walk could select the folder again and go
on, as the ordinary inventory does, if the count check at the end still holds
over the gap.

#### AUD-128 - A retained selection holds its session while its changes wait

**Latent. Small. `imap`. Not new.** `run_held` in
`crates/imap/src/account/changes.rs` publishes pages with the lease held. If a
pass fills the stream and the consumer reads the first message from that same
selection before taking the next page, both wait for each other. The other
strategies put their pages aside and give the session back first. Here the lease
also keeps the selection's generation alive until the checkpoint is out, so
releasing it early needs the commit check the retained inventory walk uses.

#### AUD-106 - A backfill acknowledgement sent before its receiver leaves can be withheld

**Latent. Small. `sync`. Read from source, not run.** A consumer submits an
acknowledgement and then drops its receiver. If the writer handles the request
after the departure, the departure has already counted the page as lost, so the
writer withholds the row and the page is walked again. The change lane judges
this when the acknowledgement is submitted (`AckRequest::admitted_whole`); the
backfill lane does not. A consumer that awaits the acknowledgement before
dropping the receiver is not affected.

#### AUD-107 - A backfill of more than 1,024 partitions cannot finish if acknowledgements wait for the end

**Latent. `sync`. Read from source, not run.** Each partition keeps its own
registration until it is acknowledged, and registering one more than
`PENDING_BOUNDARY_CAP` in `crates/sync/src/cursor/coverage.rs` drops the oldest
and counts it as a lost page, even if the consumer read it. A consumer that
acknowledges everything at the completion marker never sees the marker: the walk
is held to have lost a page and runs again, with backoff, for good.
`reference/sync/backfill.md` "Backfill flow control" allows any acknowledgement
schedule. Fixed plans over UID ranges can have that many partitions. Hold the
walk back at the cap, or stop counting an evicted page that was read as lost.

#### AUD-108 - Saved backfill tokens are cumulative for a restart that refuses them

**Documentation defect, maybe a simplification. `sync`.**
`reference/sync/backfill.md` "Backfill flow control" and the comment on
`BoundaryEntry::subsumed` say that each page token stays whole so an application
can save any one and acknowledge it after a crash. "Completion integrity across
consumer replacement" says a prior attachment's backfill receipt is withheld
before the claim lookup and imports nothing, and the writer does that. Decide
which holds for backfill. If the second does, a backfill token need not encode
its whole claim, and saved tokens stop growing with the square of the pages that
carry debt.

#### AUD-92 - Debt only a covering walk can close needs one uninterrupted walk

**Latent. `sync`.** A walk continued from a position proves nothing. If a scope
owes debt that automatic repair will not close (blocked, or without a repair
target), `BackfillPlan::resume_position` starts over once the walk has reached
its end. If sessions are shorter than the walk, each start is interrupted and
continued, so the covering proof is never earned and the marker never becomes
durable. The mail itself is delivered. Two related gaps: the orchestrator settles
a scope when the marker is published and never learns that the writer withheld it
for open debt, so a repair that closes the debt completes the scope only at the
next attach; and a complete rebaseline End carries no coverage report, so a sweep
closes no debt either.

#### AUD-113 - Runtime schema test cites an attach-time refusal

**Documentation defect. Small. `sync`.** The comment above
`a_runtime_schema_refusal_re_enumerates_the_scope_in_the_same_session` in
`crates/sync/src/engine/rebaseline_tests.rs` uses JMAP's retired id encoding
as an example of a payload refusal first found by a changes poll. Attach
now checks that version through `validate_cursor_payload`. A malformed body
under the current version still illustrates the runtime case.

#### AUD-11 - Reference pages and comments state things that are false

**Live documentation defect. Small. Several crates, so run it alone or split it
by crate.**

- `reference/net.md` "Two-tier handle", and `NetInner::governor`: accounts do
  not share host quotas. `DavDispatch::new`: DAV registers no rate bucket.
- `rate.rs`: a 429 no longer refunds; the Graph cost and scope are wrong.
- `RetryPolicy::initial_backoff` and `backoff_for`: the jitter is proportional,
  not decorrelated. `backoff_for`'s doc sits on `server_wait_refusal`.
- `AccountSpec::execution_timeout`, the Graph and Google constants and
  `reference/graph/account.md`: the budget starts with the call.
- `RequestBuilder::replay` names a function that does not exist.
- types `lib.rs` (no workspace dependencies), the `ThrottleKey` doc, the
  `Error::Unsupported` mentions, the `ReconcileAdvice` doc.
- `reference/error-model.md`: the `debug_assert!`, `derive`'s inputs, the
  missing `Cancelled`.
- sync module docs: `multiplexer/poll.rs`, `backfill/checkpoint.rs`,
  `backfill/runner.rs`, the `LiveSupersedes` type, `engine/mod.rs` (`lane`),
  the `backfill_lane_flow_control.rs` header. `reference/sync/stream.md` still
  says "broadcast". jmap `inventory_partition_stream`: it advertises `Full`.
- Comments citing ids from deleted ledgers (`sync-D5` and similar) and "Audit
  boundary" notes, across the workspace.

#### AUD-32 - An unread complete rebaseline End can block pause

**Live defect. `sync`.** Drop the last numbered receiver after the writer
enqueues a complete End but before the receiver reads it. The End's
`register_end_splice` change checkpoint still gates `pause` and
`checkpoint_now`. `ChangeDelivery::send_rebaseline_unit` sends to a specific
cohort without recording which receivers could take that token for the
departure sweep. `Writer::retire_issuance` only revokes settlement authority.
With no receivers the repair worker skips the scope, so no replacement End
supersedes the registration. Track actual cohort reachability and preserve
both the outstanding repair demand and any token already read.

#### AUD-60 - A second writer on an attachment's control can shut its retirements

**Latent. Source-traced. `sync`.** `SyncEngine::attach` returns the attachment's
`SyncControl`, and the public `WriterHandle::spawn` accepts it. `ack_writer`
builds `SealAttempts` on that control even when `bind_exposure_writer` says
another writer owns it. Dropping the second writer, polled or not, marks the
shared writer state `Exited` and seals the shared retirement registry while the
engine's writer is still running. Later provider deletions then register no
retirement and fall back to a queued reset, topology cuts refuse, and a pause
in that window can report the deleted folder's rows. The second writer also
drains the shared retirements and settles the shared backfill losses against
its own store, so over a different store it can take a loss whose rows the
attachment still holds. Decide what a writer that does not own the control may
touch, and enforce it at construction: guarding the seal alone leaves the
drains.

### Behaviour to build

The yardstick in `AGENTS.md` settles these.

#### AUD-20 - Background Graph batches carry 3 ids instead of 20

**Measurement first. `graph`.** e2c11058 did this to protect mail opens. It may
slow a large mailbox's first sync noticeably, and no measurement was recorded.

### Cleanup and refactors

#### AUD-105 - Correct who consumes the IMAP negotiation warning

**Stale explanation. `sync`.** `reference/sync/errors.md` and the comment on
`an_inventory_warning_reaches_the_change_stream` in
`crates/sync/src/multiplexer/fusion.rs` describe a shared `AtomicBool` that
the changes path can spend. Only inventory takes the one-shot under the pool
mutex (`crates/imap/src/account/pool.rs`, `take_qresync_warning`). The changes
path reads `qresync_negotiation_reason` without consuming it. Align both
explanations with `reference/imap/sync.md` on QRESYNC negotiation.

#### AUD-99 - Correct the deferred refresh example in the detach comment

**Stale comment. `sync`.** The writer deadline comment in
`crates/sync/src/engine/mod.rs` names the deferred worker's membership
refresh as a poll without a shutdown arm. In `engine/attach.rs` that
refresh selects shutdown both at the mutex and during the read. Remove
the example and keep the explanation of separate phase budgets.

#### AUD-23 - Decide the newest-first mail inventory contract

**Open decision. `types` and mail providers.** Part 3 row 25 leaves the
ordering promise open. `Account::inventory_stream` in `types/src/account.rs`
has no order contract. Graph's `GraphScope::delta_path` sends no `$orderby`
for messages. [Microsoft documents](https://learn.microsoft.com/en-us/graph/delta-query-messages)
no guaranteed order without `$orderby=receivedDateTime+desc`. Graph's EWS
public-folder walk in `account/public_folder.rs` scans oldest first for its
keyset watermark. Settle the guarantee and exceptions before promising
newest-first delivery on the trait.

---

## Part 2 - Questions for the owner

#### AUD-Q1 - What is stored sync state owed across versions?

After an app rollback, attach finds a newer ledger and clears every cursor,
waiver and repair record, then re-syncs the account. The plans had a newer row
refuse instead. The code says "no compatibility is owed across builds", an
agent's statement from before v0.1.0. The ledger's format has moved to version
34 in about three months, so most rollbacks will hit this.

Options: re-sync quietly as today; refuse with a clear reason; or refuse unless
the application says to discard. The third looks best. If quiet re-sync stays,
decoupling the ledger format from the error vocabulary would make it rarer.

#### AUD-Q2 - Who owns durable sync state?

One plan has the consumer commit items and position in a single transaction; the
other has the engine write to a store the consumer supplies. Agents built the
second and added acknowledgement ordering. The crash windows are now mostly
covered, at the cost of tokens, fences, generations, markers and sweeps. A user
would probably notice nothing; a consumer would have far less to implement.
Repeated defects in who owns a lost page, a retired lane or a copied debt
report are running costs of the current model. A
rewrite would be very large, so the question is whether it deserves a design
before more is built on top.

#### AUD-Q3 - One acknowledging receiver per account, or several?

An entry ruled on 2026-09-06 assumed exactly one. An agent later changed the
contract to several that share one store (b5772ac4) without asking. The engine
does not check it, and one receiver's acknowledgement can erase evidence another
never committed.

#### AUD-Q4 - Should `pause` wait for the consumer's acknowledgements?

It does, without a time limit. The alternative returns once running calls end
and lists what is unacknowledged.

#### AUD-Q5 - What server text may be kept?

- Support-only text, which can include recipient addresses, is stored in the
  consumer's database and readable through `diagnostics()`, the public cause
  chain and some `Display` output. The plan said it was not part of the public
  surface, yet also required the public chain.
- Provider error bodies are not kept at any consent level (05149fbe). The plan
  wanted them, capped, for support. This is safer for secrets and worse for
  diagnosis.

#### AUD-Q6 - Which unused published code should go?

Each removal takes away something a consumer could do, or was kept on
instruction:

- the scheduler's `submit` and `pull` path with `LaneQueue`, and
  `LiveSupersedes` (both restored on the owner's instruction)
- the `TimeWindowed` and `PageCount` planners with open-pages resume (decide
  after AUD-2)
- `PollSchedule`, `Multiplexer::fuse_inventory_done` and `register_cursor`
- the region repair lane, and the idempotency salt payload
- `RequestCost`, `Net::detach_account`, `AccountNet::bearer`
- `PauseReason::TenantThrottle`
- clock skew's knob and warning (STR-147)

#### AUD-Q7 - Should the two big type shapes change?

The `Account` trait has 116 methods where the plan had about 17, and
`PartialCommit` lives inside `AccountError`. Neither affects a user. Splitting
the trait could be tried one lane at a time, contacts first; moving
`PartialCommit` touches nearly every provider. An agent wrote the recorded
decision to keep one trait.

#### AUD-Q8 - May a bulk operation overwrite another client's change?

When a flag or delete did not take effect, the engine may apply it again. That
can undo a change someone made elsewhere in between. An agent chose this.

#### AUD-Q9 - Is `download_to` still wanted?

The plan had a resilient download on the engine. It was never built, and nothing
tracks it.

#### AUD-Q10 - Should old TLS 1.2 servers be refused by default?

Since the move to straumr, servers without Extended Master Secret are refused
unless the consumer opts out. Safer, but an old on-premises server stops
connecting.

#### AUD-Q11 - What does a user see when a Graph folder stops on an operator barrier?

The folder stops until someone calls the block, waive or release door. The
engine side is built; what the application shows is undecided.

---

## Part 3 - Drift the owner has not ruled on

"Agent" means an agent argued for it in a comment, document or commit. "Nobody"
means no decision was found. The last column is the scouts' view, not a ruling.
A ruling given only in conversation would not have been found.

### Net and transport

| # | Plan wanted | Code does | Decided by | Against the plan |
|---|---|---|---|---|
| 1 | reqwest and native-tls | straumr for HTTP, TLS and proxying | Unrecorded; probably the owner | Different |
| 2 | No production override for bad certificates | A shared client that accepts them, used by JMAP's flag | Agent | Better for self-signed servers |
| 3 | One rate bucket per host, shared by accounts | Per account and API surface | Agent | Better |
| 4 | The rate governor also caps requests in flight | A separate concurrency limit | Agent | Better |
| 5 | Background quota divided, 25 percent reserved for foreground | Per-request work class, ordered queues, one reserved slot | Agent | Better |
| 6 | Sleep `Retry-After` up to 60 s inside net | Up to 5 s; the engine owns longer waits | Agent | Better |
| 7 | A 429 refunds its cost | It keeps its cost | Agent | Better |
| 8 | Network errors are always retried | Only when safe to replay, with commit evidence | Agent | Better |
| 9 | Microsoft throttles hold the whole tenant | Per-mailbox budgets; removed one day after being filed as "waits for the owner" | Agent | Better |
| 10 | Automatic trace ids, and path and account on the request span | The consumer installs trace context; neither field recorded | Agent | Better privacy, weaker support view |
| 11 | IMAP and SMTP use net only for the meter | They share `bifrost-net-core` | Agent | Meets the aim |
| 12 | A missing `Location` is an error; 410 always invalidates a cursor | Passed through; only if a cursor was sent | Agent | Better |
| 13 | Transport errors stay raw | `HopPolicy` carries a finished `AccountError` | Agent | Slightly worse |
| 14 | No global transport handle | Two global `Net`s behind the simple constructors | Agent | Neutral |
| 15 | Rate-limit overrides per JMAP deployment | None for JMAP or DAV | Nobody | Slightly worse |
| 16 | No protocol helpers in net | `status_line`, `pagination` and `resumable` live there | Agent, piece by piece | Neutral |
| 17 | Transport handle built with its account | Registration transfers, tokens, generations | Nobody, as a whole | Worse to maintain |

### Sync: planning and polling

| # | Plan wanted | Code does | Decided by | Against the plan |
|---|---|---|---|---|
| 18 | Resume inside an interrupted partition | JMAP and Gmail mail does; DAV starts over | Agent | Worse for DAV |
| 19 | Slow down only after five quiet polls | Failures count too | Nobody | Worse; AUD-4 |
| 20 | Push reconcile always `Normal` | `Normal` except for `Foreground` accounts, which keep `Foreground` | Agent | Higher priority on `Foreground` accounts |
| 21 | One multiplexer, most active scope first, Inbox tiebreak, five-minute cycle | One poll task per scope, starting at 60 s | Nobody | Worse when push is down; AUD-12 |
| 22 | Speed up after two changes | After one | Nobody | Slightly better |
| 23 | Give way at every protocol batch | A permit lasts a whole drive or partition | Agent | Worse on paper |
| 24 | The consumer sets a backfill policy | The account advertises its partitioning | Agent | Better |
| 25 | Newest-first time windows | Unused; order depends on the provider | Agent; the promise itself, nobody | Fine while providers list newest first |
| 26 | `LiveSupersedes` hides stale inventory | The filter is never filled | Agent | Better unfilled |
| 27 | A provider `concurrency_hint` | Per-provider limits in net | Agent | Better |
| 28 | Workers pull, then acquire | One admission dispatcher | Agent | Better |

### Sync: state and delivery

| # | Plan wanted | Code does | Decided by | Against the plan |
|---|---|---|---|---|
| 29 | A newer row refuses to load | Account cleared and re-synced | Agent | Worse; AUD-Q1 |
| 30 | Cursor envelopes migrate | Exact payload match, or a full re-sync | Agent | Worse for layout changes; AUD-5 |
| 31 | Two conflicting readings of durability | Position written after the ack, to a second store | Agent; the whole, nobody | AUD-Q2 |
| 32 | A small checkpoint store | 13 required methods, many atomic | The sum, nobody; the fencing goal is the owner's | Worse to implement |
| 33 | Consumer saves batch and checkpoint | Also staging, verdicts, generations and ack tokens | Nobody, as a whole | Worse |
| 34 | Restart a scope and carry on | Rebaseline demands and sweeps | Agent | Better result, heavier contract |
| 35 | Restart a renumbered folder silently | Durable lineage, announced generations | Agent | Better |
| 36 | Warnings for what cannot be represented | A durable debt ledger with proof and policy | Agent | Better idea, heavier than users need |
| 37 | No error text in durable formats | The ledger stores a full error digest | Agent | Slightly worse; AUD-Q1 |
| 38 | Nothing accumulates without bound | Unacknowledged backfill evidence does | Agent | A real trade; the ledger keeps a number, a stamp and the readers per page |
| 39 | A broadcast that warns slow consumers | Bounded lossless queues, a lossy ring for observers | Agent | Better |
| 40 | One consumer | Several acknowledging receivers | Agent, unargued | Unclear; AUD-Q3 |
| 41 | The cursor envelope is internal | A public codec | Agent | Follows from the typed store |
| 42 | The engine depends on types only | Also on `bifrost-net-core`, for bandwidth | Agent | Acceptable |
| 43 | One cancellation tree and one registry | About a dozen generation and epoch counters | Nobody, as a whole | Worse to maintain |

### Sync: control, push and mutation

| # | Plan wanted | Code does | Decided by | Against the plan |
|---|---|---|---|---|
| 44 | `pause` returns the latest durable checkpoint | Waits for every acknowledgement | Agent | Worse without a limit; AUD-Q4 |
| 45 | `checkpoint_now` flushes and exits | Flushes and carries on | Nobody | Better, but undocumented |
| 46 | Dropping `Control` checkpoints | Does nothing | Nobody | Better |
| 47 | A thin control handle | `SyncControl` does about ten jobs in 2,011 lines | Nobody | Worse to maintain |
| 48 | The consumer owns push subscriptions | The engine tracks subscription debt across seven states | Agent | Better for users, heavy |
| 49 | Bulk input streams | A list in | Nobody | Worse |
| 51 | Read back, then mark skipped | May apply the change again | Agent | AUD-Q8 |
| 52 | The engine never classifies | Two protocol checks | Agent | Worse; AUD-9 |
| 53 | About ten engine errors, with `InvalidConfig` | 32, including `InvalidConfig`. Control waits still use account errors | Agent and nobody | Mixed |
| 54 | A settled list of metrics and spans | About half, without account labels | Agent and nobody | Partly met |
| 55 | Hints dropped when the push queue is full; retries sleep in place | A lossless set; the scope is deferred | Agent | Better |

### Types and the error model

| # | Plan wanted | Code does | Decided by | Against the plan |
|---|---|---|---|---|
| 56 | A leaf error with one recovery | `PartialCommit` inside it, two recoveries | Agent; the owner had asked for a spec | Better capability, worse placement; AUD-Q7 |
| 57 | A sync contract of about 17 methods | One trait of 116 | Agent | Worse shape; AUD-Q7 |
| 58 | Diagnostics are not public | Public, and stored whole | Agent | Worse for privacy; AUD-Q5 |
| 59 | The recovery table ignores protocol | Generic server errors distinguish SMTP and LMTP 5xx from HTTP 5xx | Agent | Worse |
| 60 | Warnings carry no `AccountError` | They can | Agent | Useful, with a real hazard |
| 61 | Wire causes are diagnostic only | Documented as something to branch on | Agent | Worse as a promise |
| 62 | Hold policy belongs to the engine | It sits on `AccountError` | Agent | Better model, wrong crate |
| 63 | Retry hints are plain values | One variant uses tokio's clock | Agent | Better behaviour, extra dependency |
| 64 | A vocabulary crate | Also codecs, push leases, recurrence expansion | Nobody, as a whole | Worse; moving recurrence out is the best first step |
| 65 | Kind and cause passed separately and checked | Kind derived from the cause | Agent | Better |

### Rulings by the owner that the scouts found

These departures are settled and are not open drift:

- unknown send acceptance returns `Err` (2026-12-06)
- the engine owns push sessions (2026-10-21)
- the checkpoint store refuses writes that are no longer current (2026-12-06)
- a separate observer subscription, and unacknowledged pages at detach belong to
  the consumer (2026-09-06)
- a bounded backfill lane (2026-09-04, revised 2026-09-06)
- the raw broadcast sender is not exposed, and the doors that bypass lineage are
  gone
- `Scheduler`, `fanout`, `LiveSupersedes` and similar stay (`AGENTS.md`)

**"Ruled" is not a reliable word in this repository.** Commits and comments use
it for the owner's decisions and for agents' conclusions alike, often without
saying whose it was. New rulings should name the owner.
