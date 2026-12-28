# Server clock advisory

How the engine finds out that a server and the local computer disagree about
the time, what it tells you, and which cases it cannot see. Where the readings
come from is in
[Server clock readings](../net/observability.md#server-clock-readings). The
code is `crates/sync/src/clock.rs`: `Judge` has the policy and does no I/O,
and `ClockWorker` runs it, one worker per attachment.

An enterprise user whose computer clock is wrong sees calendar times, reminders
and scheduled sends go wrong with no visible cause, and expects the mail client
to say so once. The engine therefore reports the difference. It changes no
clock, and no sync decision rests on the difference.

## Reading clock health

`SyncEngine::clock_health(account)` returns a retained watch of `ClockHealth`,
so a late subscriber sees the current state. It has one entry per server origin
that the installed account has a reading of:

- **`Healthy`**: the server is within `ClockConfig::skew_warn` of the local
  clock.
- **`Skewed`**: it is further away. Either clock can be the wrong one. Several
  servers skewed alike suggest the local one.
- **`Unknown`**: the server gave no usable reading in the last hour, or it
  deviates and the deviation is not confirmed yet.

An account without entries has no server that tells the time, such as a mail
account on IMAP and SMTP alone, or has not been answered yet. The offset is
the one found when the state was established. Readings that agree with it do not
wake the watch.

`ClockSource` names the server and hides it from `Debug`, because the host can
identify a user or an organization. Don't hold a borrow of the watch: the
worker's next update waits for it. The worker holds no lock at that moment, so
nothing else waits.

## How a reading becomes a verdict

`EngineConfig::clock` has the one setting, `ClockConfig::skew_warn`, 5 minutes
by default. A reading is an interval of possible offsets and counts only if the
whole interval is on one side of the threshold.

A reading within the threshold makes the server healthy at once. A skew needs
two readings:

- At least 60s apart, so that a computer that just woke can correct its clock
  first.
- In the same direction, and agreeing within 5s beyond their own uncertainty.
- With the local wall and monotonic clocks agreeing within 5s on the time in
  between.

The rules together also reject a server that repeats an old answer: its
apparent offset changes by the time in between, unless the local clock was set
back by just that much.

A subscription can skip readings that newer ones replaced. Two agreeing
readings are evidence of a clock at that offset whatever came between them, so
the engine keeps no history. A verdict or a first reading lapses after an hour
without support, by whichever local clock says that more time passed.

## Warnings

The change stream gets one `WarningKind::ClockSkew` per incident, with the
server and the offset. The text for the user does not name the host or say
which clock is wrong; the support-only detail names the host.

- **Delivery**: the engine offers the warning until a numbered receiver takes
  it, since the first readings usually precede the first subscriber. An
  observer receives a copy only then. A clock corrected first cancels it.
- **One cause, one warning**: a delivered warning covers every server skewed in
  the same direction whose offset agrees with the delivered one. A covered
  server covers no other, so the offsets cannot drift away from what the user
  was told.
- **Repetition**: a server's incident is over when a reading is within half the
  threshold. A confirmed skew in the opposite direction is a new incident. A
  larger one in the same direction is not, and neither is one that lapsed and
  returned.

## Replacing and detaching the account

Verdicts and warning history belong to the attachment and survive a reattach,
because a reading is a fact about two clocks and not about a connection. Health
and warnings include a server only after the installed account's stream has
reported a reading of it. A user is not told about the clock of a server the
account no longer uses.

The account is swapped before `account_generation_tx` announces it. The worker
therefore compares the installed `Incarnation`'s generation with the one its
stream belongs to, before each reading and directly before each offer. If you
supply one `AccountNet` to several opens, they share its readings, and the
account's servers are all those that handle contacts.

Detach cancels the worker and closes the watch. A consumer holding a borrow can
delay the close.

## What it does not see

The engine sends no request to read the time, so these cases stay silent:

- A clock so wrong that TLS or sign-in fails.
- A server whose answers always pass through a cache.
- A server contacted only by exchanges longer than 10s.
- An account too idle for two readings within the hour.

Backfill does not use the offset. Its time windows cover all time whatever the
local clock says (see [Backfill](backfill.md#backfill)).
