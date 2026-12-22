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

#### AUD-2 - An interrupted JMAP or Gmail backfill starts again from the first message

**Live defect. Large; break up. `types`, `sync`, `jmap`, `google`.**

Both advertise `InventoryPartitioning::Full`, and `BackfillPlan::resume`
(`crates/sync/src/backfill/plan.rs`) gives a fixed plan two answers: marker
present, skip; otherwise walk everything. A restart, or a failure inside the
walk, loses all progress. From bifrost's own Gmail quota constants, 100,000
messages take about 5.5 hours in one uninterrupted attachment (arithmetic, not
measured), so a large mailbox may never finish. JMAP could resume until
b9607ff4 moved it to anchor paging; the commit does not mention the loss.

1. Engine contract: a provider attaches an opaque position to a backfill page,
   the acknowledged row stores it, the next walk receives it. IMAP's
   `InventoryProgress` is a working model. This step also decides when a
   resumed walk may earn a completion marker. Today it never does, so a
   resumed Graph or sticky IMAP cold start is listed a second time at the next
   attach.
2. JMAP: resume from the anchor id, with a rule for a deleted anchor.
3. Gmail: needs a live check of page-token lifetime, or a date-bounded query.

Add tests with one partition of many pages, the shape JMAP, Gmail and DAV run.
The existing flow-control tests mostly use many partitions of one page.

#### AUD-5 - A provider cursor-format change re-syncs the whole account

**Latent defect. Medium. `types`, every account crate, `sync`. Land it before
the next payload version bump.**

`OpaqueChangeState::open` (`crates/types/src/cursor.rs`) accepts one exact
version, and any other leads to an account-wide clear at the first changes
call. That is right when a bump changed object ids (Graph v2, JMAP v2 and v3,
DAV v2). It was not needed for Graph v3, v5 or v6, and probably not v4. Let a
provider say what a retired payload means: migrate it, reset this scope, or
reset the account, with account reset as the default. v0.1.0 is tagged, so the
next bump may be the first a user pays for.

#### AUD-9 - The engine decides by protocol in two places

**Latent defect. Medium. `types`, `graph`, `imap`, `sync`.**

`classify_item_outcome` (`mutation/campaign.rs`) special-cases an EWS move, and
`inventory_resume_demand` (`engine/establish.rs`) trusts only IMAP to resume an
interrupted inventory. Correct today, but a downstream provider with either
property has no way to say so. Let the account declare both.

#### AUD-10 - Bandwidth reads 0, or caps too loosely, when a consumer mis-wires it

**Latent defect. Small to medium. `sync`, `net-core`.**

`Control::bandwidth_observed()` returns 0 forever without
`with_bandwidth_meter`, which looks like no traffic. Separately, a consumer
with its own `Net` for one leg and defaults for another gets a cap that is
silently too loose. Return an `Option` or read it from the account, and report
the mismatch.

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

#### AUD-84 - Rescheduling one JMAP occurrence can leave guests on the old time

**Live defect. `jmap`.** In `crates/jmap/src/sync/calendar_ops.rs`,
`update_occurrence` requests scheduling only when the participant edits
are nonempty. An organizer changing just the time or location of a patched
occurrence writes the override without `sendSchedulingMessages`, which
defaults to false (draft-26 section 5.9). Check the effective occurrence
changes before composing the override and test the outgoing set for a
reschedule with unchanged guests and for a personal edit.

#### AUD-38 - A stalled membership read blocks later reopen requests

**Latent defect. Small. `sync`.**

After a folder creation, the reopen listener holds the reopen lock through
`re_establish_scope_inner` in `crates/sync/src/engine/recovery/scoped.rs`.
Its best-effort `link_discovered_memberships_at` call has no timeout or
shutdown arm. A stalled listing blocks later recovery and lifecycle requests
until detach aborts the listener. Bound this read and restage the worker
deadline tests in `crates/sync/tests/detach_close_clamp.rs`, which park that
dispatch and measure its stream's destruction time.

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

#### AUD-72 - Scheduler admission documentation reverses the drive lease order

**Documentation. Small. `sync`.** `Scheduler::admit` tells callers to
acquire the permit outside any drive lease. The single-permit engine test
in `crates/sync/tests/scheduler_admission.rs` repeats that order. Both
the poll loop and the push reconciler enter `with_drive_entry` before
`admit_drive`, as `reference/sync/scheduling.md` describes. Following the
API advice would let a duplicate drive hold a permit while waiting for
the lease. Align both comments with the actual order.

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

#### AUD-19 - `StrategyDowngraded` means two different things

**Small to medium. `types`, `imap`, `google`, `graph`, `sync`.** IMAP and the
engine use it for a slower sync strategy; Gmail and Graph use it for flags they
could not store. Split it, and put each payload in its variant.

#### AUD-20 - Background Graph batches carry 3 ids instead of 20

**Measurement first. `graph`.** e2c11058 did this to protect mail opens. It may
slow a large mailbox's first sync noticeably, and no measurement was recorded.

### Cleanup and refactors

#### AUD-21 - Net cleanup

**Small. `net` and its callers.** Rename
`into_account_error_with_throttle_scope`. Remove the unscoped governor methods,
which duplicate the scoped ones. Say in `is_proven_refusal` that a gateway could
answer 429 after a commit. Explain or restore the 60-second idle pool timeout;
the plan said 90.

#### AUD-22 - Sync cleanup

**Small. `sync`.** One lane mapping beside `Checkpoint` instead of two that
disagree (`CheckpointLane::of`, `DurableStream::of`). A typed bad-config error
instead of `Error::Other`. Make `BudgetGate::acquire` and the registry fences no
production caller uses (`claim_drive`, `scope_cancel`,
`replace_topology_preserving_cursors`) crate-private. Drop the second
`with_bandwidth_registry`, the pass-through throttle wrappers and the no-op in
`with_failures`.

#### AUD-23 - Types cleanup

**Small. `types` and its callers.** Fold the four `AccountOperation` tables into
one. Rename `GmailSignal`, which four Google APIs share. Drop the unused
`_scope` parameters. Give `Cancelled` its own bucket, so `Fatal` stops accepting
a closed account. State newest-first on `inventory_stream`'s contract, and check
what order Graph lists in.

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
| 18 | Resume inside an interrupted partition | JMAP, Gmail and DAV start over | Agent | Worse; AUD-2 |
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
| 53 | About ten engine errors, with `InvalidConfig` | 31, without it; control waits posing as account errors | Agent and nobody | Mixed; AUD-22 |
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
