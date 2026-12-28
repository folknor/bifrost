# bifrost-jmap deferred work

Items consciously left in place. Each has a rationale and a revisit
trigger. This file is not a TODO list - it exists so the next person
who looks at these spots doesn't redo the analysis from scratch.

Unimplemented spec work lives in the per-RFC plans (`MDN.md`,
`SMIME.md`, `SHARING.md`). API redesign history lives in `API.md`.

## Accepted micro-optimizations

### Configuration clones in `Session::capability_config()`

`Session::capability_config::<C>()` looks up the capability and calls
`C::config`. Each implementation in `core/capability.rs` clones the matching
variant's contents to return an owned configuration. Callers that only need
a reference can use a typed accessor such as `core_capabilities()`.

**Revisit when:** A consumer calls the generic getter in a hot loop.

### `CallHandle.call_id` is a heap `String`

`core/request.rs` stores `call_id: String` always equal to a short
token like `"s0"` / `"s1"`. The same string is cloned into
`RawMethodCall`.

**Why accepted:** Two tiny allocations per method call, on the order
of ~100 bytes of heap per request. Dwarfed by JSON serialization and
HTTP transfer. Fixing means switching to `usize` internally and
formatting to string at serialization time, which adds complexity to
`CallHandle`, `ResultReference`, and the response lookup path.

**Revisit when:** Profiling shows per-request overhead dominates at
the sub-microsecond level.

### SSE `Bytes` -> `Vec<u8>` copy at the parser boundary

`HttpByteStream` in `http_transport.rs` wraps net's `bytes::Bytes`
stream and calls `.to_vec()` per chunk. The SSE parser in
`event_source/parser.rs` consumes owned `Vec<u8>`. The other transport
doors return `Bytes` directly; only the SSE path still copies.

**Why accepted:** True zero-copy SSE would require rewriting the
parser to use `Bytes` with an offset cursor. SSE chunks are short
state-change notifications, not bulk data.

**Revisit when:** SSE is used for high-volume event delivery, or the
parser is rewritten for other reasons.

## EventSource as the sync-layer push fallback

`Client::event_source()` and `event_source/` are spec-correct (WHATWG
parser semantics closed out in the 2026-07 protocol-objects sweep,
including resynchronising size caps and Last-Event-ID resume) and
hermetically pinned, but the `sync/` Account impl's push is RFC 8887
WebSocket-only. Against a server that does not advertise the WebSocket
extension the engine has no push at all and falls back to polling, even
though eventSourceUrl is a mandatory RFC 8620 session property every
server provides.

The intended fix is a push-reader fallback in `sync/push.rs`: when the
session lacks `urn:ietf:params:jmap:websocket` with `supportsPush`,
drive the same `PushRouting` snapshot from an EventSource stream
(`closeafter=no`, `ping` keepalives, Last-Event-ID reconnect resume)
and advertise `push: InProcess` for that case too. This is deliberately
NOT bundled into a bug-hunt pass: it is feature-sized, it lives in the
push-reconciler territory the 2026-07 core/sync bug sweep settled, and
it deserves its own review cycle.

**Revisit when:** the next planned change touches `sync/push.rs`, or a
target server without RFC 8887 push shows up in practice.

## API cleanup still pending

### Sentinel getters on typed structs

`Email::size()` and `EmailBodyPart::size()` return `Option<u64>` in
`email/get.rs`. An omitted size yields `None` and a zero size yields
`Some(0)`. `Email::has_attachment()` returns `false` both when the server
omits `hasAttachment` and when it sends `false`.

**Revisit when:** A consumer needs to distinguish an omitted attachment
flag from an explicit `false`, or during the next pre-1.0 ergonomics pass.

## Recurrence coverage: the supported RRULE part set

In `sync/calendar_mapping.rs`, `jmap_recurrence_rule_with_until` maps
seven RFC 5545 RRULE parts to JSCalendar `RecurrenceRule` properties:
`FREQ`, `INTERVAL`, `COUNT`, `UNTIL`, `BYDAY`, `BYMONTH` and `BYMONTHDAY`.
Every other part returns `None`. Dropping a part such as `BYHOUR` would
change which occurrences the server generates.

Create and full replacement call `encode_shared_rule`, which calls
`jmap_recurrence_rule`. A rule-only patch calls
`jmap_recurrence_rule_with_until` directly. Both paths report
`Unsupported` if conversion fails. Only tests use
`jmap_recurrence_rule_from_rrule` and `validate_shared_recurrence`.

Keep both directions symmetric. When adding a part, update
`rrule_from_jmap_recurrence_rule` in the same change so a read followed
by a write preserves it. Check the property type in RFC 8984 section
4.3.3. For example, `byMonth` takes an array of strings.

**Revisit when:** a consumer has a real calendar whose rules this set
refuses, which is the evidence that says which parts to add first.

## See also

- `API.md` - archived ADR for the pre-1.0 surface redesign.
- `MDN.md`, `SMIME.md`, `SHARING.md` - per-RFC implementation plans.
