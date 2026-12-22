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

#### AUD-90 - A rebaseline sweep cannot be continued, and stops new mail while it runs

**Live defect, severe on large mailboxes. Large. `sync`, `types`, and every
account with `rebaseline_stream`.** Every first attach records a
`MissingCheckpoint` demand, and every backfill page with entries records an
`InventorySighting` one, so a sweep follows each cold start. The sweep lists and
hydrates the whole scope again (about 5.5 hours for 100,000 Gmail messages, by
quota arithmetic). `attempt` in `crates/sync/src/engine/rebaseline.rs` holds the
scope's drive lease throughout, so no poll or push publishes: new mail does not
arrive. A pause, `checkpoint_now`, detach or provider error discards all of it,
and the next attempt starts from the beginning. The sweep now waits for the
backfill, which only moves the problem behind the download. Traced, not run.

It needs a design. Candidates: stage a sweep durably so it can continue; release
the lease between pages; let a sweep compare ids first and hydrate only what the
consumer lacks, which for Gmail costs seconds; skip the sweep on a first attach
whose consumer says it holds nothing; or let a complete End also earn the
backfill completion marker. The `BackfillTurn` limits in
`reference/sync/rebaseline.md` go away with it.

#### AUD-91 - Losing a page discards the backfill rows that precede it

**Live defect. Medium. `sync`.** A numbered receiver that departs holding
unacknowledged pages records a loss, and the writer then deletes every backfill
row of the scope (`discard_backfill`). That was free while a `Full` plan started
over anyway. Now it throws away the stored position, so a consumer that
reconnects its stream, or drops it just before `detach`, sends JMAP and Gmail
back to the first message. The row need not go: a loss is always a live,
unacknowledged publication, and for a plan of one partition a row acknowledged
before the first lost publication ends before the hole. Record the lowest lost
publication number with the request, and let the writer settle the request
without deleting when the stored row's publication, or a row from an earlier
attachment, precedes it. Check a row written while the loss was being recorded,
and take this together with BUG-736.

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

#### AUD-93 - JMAP inventory claims coverage of ids the server left unanswered

**Suspected. Small. `jmap`.** `email_walk` in `crates/jmap/src/sync/inventory.rs`
drops an id that `Email/get` returns in neither `list` nor `notFound`, and still
ends the walk as complete. The walk now stops reporting positions at that point,
but nothing records the missing message. The rebaseline walk treats the same
answer as a contract violation (`Repair::entries`). Raise an obligation, or end
the walk the same way.

#### AUD-5 - The engine learns what a retired cursor means too late

**Latent defect. Medium. `types`, every account crate, `sync`. Land it before
the next payload bump that resets a scope or an account. A bump that only
migrates does not need it.**

A provider now declares each payload bump in its `PayloadSchema`
(`crates/types/src/cursor.rs`), but the engine meets the answer only at the
first changes poll. Until then it installs the retired cursor as `Ready`. No
tagged release has written a retired payload. Three cases go wrong:

- An IMAP folder with a lineage and a payload needing an account reset:
  `cursor_identity` answers `None`, so `ready_lineage` condemns the row and
  restarts the folder alone. The evidence for the account reset is deleted.
- Two retired Graph cursors under a scope reset, one a calendar with no
  backfill completion marker. While the first scope is rebuilt, the calendar's
  backfill calls `rebaseline_domain`, gets an error, and walks an ordinary
  window without sighting repair. An event that leaves the window before the
  calendar restarts, and is then deleted, stays with the user.
- A returning folder whose stored row is the only evidence of an account reset:
  `establish_if_absent` (`recovery/scoped.rs`) checks the outer envelope alone,
  then deletes the row.

Add a pure, fallible `Account` method that answers from the same schema, routed
by scope in a composed account. Consult it at the raw attach preflight, before
inventory detection, selection and lineage in establishment, and in
`establish_if_absent`. A scope verdict must enter the classified retirement
path, because attach contains only `DisableScope` errors. Test the three cases
above, then declare Graph 2 to 5 as `ResetScope`: those bumps changed no ids.

#### AUD-9 - The engine decides by protocol in two places

**Latent defect. Medium. `types`, `graph`, `imap`, `sync`.**

`classify_item_outcome` (`mutation/campaign.rs`) special-cases an EWS move, and
`resume_covers_prefix` (`inventory_walk.rs`) trusts only IMAP to resume an
interrupted inventory. Correct today, but a downstream provider with either
property has no way to say so. Let the account declare both.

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

#### AUD-63 - Backfill can project another folder's removals onto this folder

**Suspected. `sync`.** `InventoryValidator::check_extent` allows a clean
partition batch with an unrelated coverage domain, including another scope.
The report proves nothing, but `PagePublisher::publish_inventory` projects
the removals against the requested scope. A clean batch naming archive in an
inbox walk can therefore remove inbox membership. Check scope independently
of whether the batch reports debt. Keep same-scope extent policy separate.

#### AUD-64 - Held backfill pages consume the same suppression twice

**Latent. `sync`.** A caller of `BackfillRunner::run_partition` can supply a
populated `LiveSupersedes`. The first `filter_inventory_supersedes` consumes
the matching id and excludes it from the kept count. The runner holds the
original batch. `HeldPage::publish` filters again with the id gone and sends
the stale entry or removal. Preserve the first exclusion through publication.
This needs no producer in the engine, which leaves the set empty.

#### AUD-65 - Backfill can record a barrier before refusing its generation

**Suspected. `sync`.** A folder batch can name a different identity generation
while the walk fence still matches. `BackfillRunner::run_partition` calls
`InventoryWalk::judge` before the publication lineage check. The writer's
`admit_walk_request` checks the scope and walk fences, but `WalkStamp` has no
page identity. A full-scope barrier can therefore block the folder or consume
a waiver even when publication refuses the page. Check the batch identity
before barrier judgment as well as at publication.

#### AUD-60 - A second writer on an attachment's control can shut its retirements

**Latent. Source-traced. `sync`.** `SyncEngine::attach` returns the attachment's
`SyncControl`, and the public `WriterHandle::spawn` accepts it. `ack_writer`
builds `SealAttempts` on that control even when `bind_exposure_writer` says
another writer owns it. Dropping the second writer, polled or not, marks the
shared writer state `Exited` and seals the shared retirement registry while the
engine's writer is still running. Later provider deletions then register no
retirement and fall back to a queued reset, topology cuts refuse, and a pause
in that window can report the deleted folder's rows. The second writer also
drains the shared retirements and settles the shared discard requests against
its own store, so over a different store it can clear a request whose rows the
attachment still holds. Decide what a writer that does not own the control may
touch, and enforce it at construction: guarding the seal alone leaves the
drains.

### Behaviour to build

The yardstick in `AGENTS.md` settles these.

#### AUD-16 - Retirement of Graph's injected account transport

**Medium. `graph`, `net`.** Retiring the injected `AccountNet`, `retag` and
`bind_account` needs an equivalent way to supply an already attached handle
with caller-owned account policy or an owner ruling.

#### AUD-17 - Telemetry gaps

**Medium. `net`, `dav-core`, `jmap`, `imap`, `smtp`, `sync`.** No server host
recorded for JMAP and DAV. SMTP submission from a mail account logs nothing
unless the consumer enables `bifrost-smtp`'s `tracing` feature. Sync has no
histograms, and no counters for items, bytes, warnings or retries.
`RetryStopReason` is discarded in `translate`, so nobody can tell a third
failure from a first.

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

#### AUD-96 - Give the stored cursor tags one source

**Latent defect. Small. `types`.** The encoder in
`crates/types/src/wire/cursor.rs` writes `ObjectType::cursor_tag` and
`ProtocolKind::cursor_tag`; the decoder matches its own `OBJTYPE_*` and
`PROTOCOL_*` constants. The values agree today. A tag added to one side only
would write rows the decoder refuses. Decode from the same table and round-trip
every variant; the DAV protocols, `ContactGroup` and `EmailSubmission` have no
such test.

#### AUD-23 - Decide the newest-first mail inventory contract

**Open decision. `types` and mail providers.** Part 3 row 25 leaves the
ordering promise open. `Account::inventory_stream` in `types/src/account.rs`
has no order contract. Graph's `GraphScope::delta_path` sends no `$orderby`
for messages. [Microsoft documents](https://learn.microsoft.com/en-us/graph/delta-query-messages)
no guaranteed order without `$orderby=receivedDateTime+desc`. Graph's EWS
public-folder walk in `account/public_folder.rs` scans oldest first for its
keyset watermark. Settle the guarantee and exceptions before promising
newest-first delivery on the trait.

#### AUD-25 - Consider splitting the deferred inventory walk

**Refactor proposal. `sync`.** `walk_deferred_item` in
`crates/sync/src/engine/attach.rs` spans about 630 lines. Consider splitting it.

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
BUG-736, 1190, 1191, 1195 and 396 are running costs of the current model. A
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
| 17 | Transport handle built with its account | `retag`, registration tokens, generations | Nobody, as a whole | Worse to maintain; see AUD-16 |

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
| 38 | Nothing accumulates without bound | Unacknowledged backfill evidence does | Agent | A real trade; BUG-1170 slims it |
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
| 54 | A settled list of metrics and spans | About half, without account labels | Agent and nobody | Partly met; AUD-17 |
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
