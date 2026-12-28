# Structural - design hunt, November 2026

Shape and placement: the axes that should be types, and the moves, splits and
rewrites, each with the payoff it buys. Each entry is the hunters' account,
unverified. Renaming, moving and reshaping published items is fine; "it has no
users" is never a reason to remove a capability, whatever the entry argues.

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

Each entry names the hunt scope(s) that reported it. Where hunters disagreed,
both readings are recorded. The raw reports are in the commit that precedes
this file's.

## STR-147 - Server clock-skew advisory is unbuilt (`clock_skew_warn` unread, `WarningKind::ClockSkew` unproduced)

**Reported by:** the STR-046 collapse (2026-11-16).

Docs corrected 2026-11-16: the knob and `WarningKind::ClockSkew` now say
plainly they have no reader and no producer (no producer ever existed in
history). The feature itself is unbuilt and needs its own ruling before
implementation. Accepted design direction (sparred, not authorized):

- bifrost-net captures per-attempt observations: response `Date`, send and
  header-receipt instants (excluding governor waits and backoff), cache
  evidence, source origin. It declares no account-wide offset. Cached
  responses are not clock samples, and `Date + Age` is not independent.
- The account assigns meaning: which service responses are eligible, per
  service, published as a retained observable (initial snapshot plus
  updates), not a bare getter.
- The engine owns policy and delivery: healthy / skewed / unknown, warn when
  the estimate's interval lies wholly past the threshold, hysteresis to
  rearm, expiry to unknown; delivered on the account change stream outside
  backfill. `ClockSkew` gains signed offset and uncertainty; the knob moves
  out of `BackfillConfig` to that owner.
- Backfill planning shifts its instant only when an account binds an estimate
  to its inventory's time semantics, and a backward shift must be shown not to
  open a gap at the newest window's upper bound. No production account
  advertises `TimeWindowed` today.

Open decisions: endpoint eligibility per provider, the policy constants, and
whether IMAP has any usable server-time source.



