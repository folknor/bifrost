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

## STR-147 - CalDAV and CardDAV accounts report no server clock

**Reported by:** the STR-046 collapse (2026-11-16).

`Account::server_clocks` keeps its `None` default in `CalDavAccount` and
`CardDavAccount`, so a DAV account, and an IMAP account that composes DAV legs,
gets no clock advisory. `DavDispatch::server_clocks` already returns the
readings. Each crate needs a `server_clocks` method on its client that forwards
to `self.dav`, an `Account::server_clocks` that wraps it in `Some`, and an
assertion beside its test that the priority and bandwidth doors reach the
transport. Then drop "CalDAV and CardDAV use the default" from
`reference/types/account.md` and add the DAV accounts to the `clock_health`
line in `CHANGELOG.md`.
