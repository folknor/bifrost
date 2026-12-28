# WebSocket requests and push

This page covers the RFC 8887 WebSocket connection: how it is dialled,
metered and traced, the request door and its pending-response map, frame
decoding and routing, and the push lane the engine drives, with subscription
and reconnect rules. WebSocket error classification is on
[errors.md](errors.md#error-translation).

## Connection

The WebSocket transport calls `AccountNet::connect_tunnel` for the session
URL. For `wss`, it applies the owning Net's `upgrade_tls_connector` to the
tunnel. It wraps the resulting stream in `bifrost_net::MeteredStream` and
calls `straumr_ws::tokio::connect_until` with a fresh nonce and the `jmap`
subprotocol. It gives the library no deadline of its own, so the client's
timeout alone bounds the upgrade. The Host header includes any non-default port. TLS takes the
host alone, without IPv6 brackets. The request target includes the query.
The client rejects userinfo, fragments and redirects.

Both directions share the JMAP transport's `AccountNet` budget with HTTP
under the same registry account id. Admission happens below framing: frame
headers, control frames, payloads and the HTTP upgrade exchange are included,
TLS records are not. Successful reads and writes also feed the HTTP account
meter. Large sends reach the stream in bounded, paced writes. The read path
charges each byte once before the library assembles messages. Library and TLS
buffering below this boundary are outside the plaintext smoothing guarantee
in [net/admission.md](../net/admission.md#bandwidth-cap).

Net applies its HTTP and HTTPS routing rules to ws and wss. HTTP(S)
proxies receive CONNECT and any proxy credentials. Proxy TLS and origin
TLS share Net's trust settings. The factory's `accept_invalid_certs`
applies when it selects the Net. If you inject a Net, its trust settings
apply instead, including extra roots and the TLS 1.2 Extended Master Secret
policy.

The upgrade uses the shared Net trace recorder described in
[net/observability.md](../net/observability.md#trace-context), one exchange
for credential lookup, connection setup and the HTTP handshake, a 401 retry
against the same validated destination included. Each handshake is an
attempt; a 401 and a 101 with the wrong subprotocol are answered attempts,
the latter ending the exchange as a failed upgrade. The upgrade deadline
records a timeout, and dropping the caller's future records cancellation. A
successful exchange ends at upgrade establishment.

### Driving an open connection

Each connected stream owns a Tokio task that polls the two halves of the
socket concurrently. Straumr answers Pings and echoes Close during receive.
The task keeps receiving during a write, while the consumer processes a
notification and before the consumer first polls the stream. The account
owns keepalive. A single message can take longer than 60s under a bandwidth
cap, so the driver sets no separate message deadline. The incoming frame
and message limits are each 64 MiB.

The task routes correlated responses directly and queues up to 16 other
messages. If the queue fills, it closes the connection and reports
`WebSocketClosed` after the queued messages. Reconnect uses the last
consumed push state. A later checkpoint must never skip a lost notification.

The writer accepts one frame at a time and confirms success after flush.
A failed or cancelled write retires the connection because a queued frame
may still go out during receive. Dropping the stream aborts the task, even
before the first poll. The reader fails outstanding waiters on every exit.

## The request door

`send_ws` puts an RFC 8887 `Request` frame on the socket and returns the
`requestId` it assigned:

- The frame is the HTTP request envelope plus RFC 8887 metadata:
  `WebSocketRequest` flattens a borrowed `Request` beside `@type` and `id`,
  so `Request`'s serializer is the single encoder on both doors.
- The id counter is on the client-owned `WsConnection` (`client_ws.rs`), not
  the per-connection `WsStream`, so ids do not restart on reconnect, where a
  late response from the dropped connection would carry an id the new one is
  about to reuse.
- The encoded frame, envelope and `requestId` included, is checked against
  the cached positive `maxSizeRequest` of the request's session snapshot. An
  omitted or zero value is left to the cached session validation. Over the
  limit raises `Error::RequestSizeLimit` (`Request(PayloadTooLarge)`).
  `send_ws` has no `Ok(None)` lane: it writes the frame or it does not.

`Client::send_ws_awaiting` (and `Request::send_ws_awaiting`) registers a
waiter in `PendingRequests`, a map keyed by `requestId`, and returns a
`PendingResponse` that resolves to the correlated `Response`. The map is held
with the sink and the id counter in `WsConnection` on the shared
`ClientInner`, so it outlives any one connection. Four rules hold it
together:

- **Registration happens under the sink lock, before the frame is
  written.** A server answering at once cannot beat it, and a reconnect cannot
  slip between, because `connect_ws` installs the new sink and opens the new
  pending generation under the same lock.
- **A routed frame is not also yielded.** `frame_stream` hands a `Response`,
  a `RequestError` naming a `requestId`, or a response frame whose method
  responses fail to decode to the waiter for that id. Everything else is
  yielded as before: push traffic, pongs, unrouted responses, and a
  `RequestError` with no `requestId`, which is how a push-enable frame's
  rejection arrives and what ends the session `Failed`.
- **An unknown id wedges nothing.** `resolve` hands the outcome back when no
  waiter is registered, and the reader yields it as an ordinary frame.
- **Teardown is generation-stamped.** Dropping a `PendingResponse` removes
  its registration. A reconnect (`begin_connection`) bumps the generation and
  fails every waiter of the replaced connection with
  `Error::WebSocketClosed`, which retries. A read stream reaching its end
  fails only the waiters of its own generation. An old stream cannot
  answer or fail a waiter of the live connection.

## Frame decoding

`frame_stream` runs the session-divergence comparison on every response
frame's `sessionState` through `Client::note_session_state`, the HTTP door's
check, before the method responses are touched. A frame whose method
responses fail to decode still reports its truthful session state and fails
its own waiter with `EnvelopeDecode`.

A `Response` frame decodes in a single pass. `WebSocketResponse` decodes
`requestId` (RFC 8887 section 4.3.4) and keeps `methodResponses` as a raw JSON
slice for `Response::from_frame_parts`, which runs the same per-call split
(`split_call_results`) as the HTTP envelope deserializer. `decode_frame` reads
the `@type` discriminator itself and deserializes the variant from the same
bytes, because a `#[serde(tag = "@type")]` enum cannot hold a `RawValue`.

| Frame | Outcome |
|---|---|
| Unknown `@type` | Ignored |
| Malformed known push payload | `UnknownFrame` notification, which the push session turns into a broad invalidation |
| Malformed text envelope, unclaimed method-response decode failure, binary frame | Closes the WebSocket as `WebSocketClosed`; the push session ends `Failed`, retryable |
| Correlated method-response decode failure | Fails its waiter |

## Push frame flattening

`PushObject::decompose` flattens each push block once, for the WebSocket and
EventSource lanes alike, into notifications plus one merged
`PushStateChange`:

- Groups are unwrapped in wire order.
- Every `StateChange` merges into one per-account, per-type change set, and
  the last present `pushState` wins and is remembered for reconnect.
- Token-free notifications (`CalendarAlert`, `EmailPush`) come first in wire
  order, and the merged state change last, because only the state change has
  the block id a consumer checkpoints. Interrupted processing can only
  replay, never skip.

A block of only alerts advances no checkpoint, so after a reconnect those
alerts are delivered again. Repeated calendar alerts across a reconnect are
expected; closing the gap would mean giving an alert a checkpoint position of
its own, reshaping the notification type and its wire contract.

The WebSocket decoder forwards `EmailPush` and `Group` frames as push objects;
an undecodable one is a malformed push and invalidates broadly.

## The push lane

Push exposes one Connection lane when WebSocket push is available. Open
creates state but starts no reader (`WsState::new` spawns nothing and holds no
client or token). The engine drives `push_stream(lane, stop, gate)`, which
claims the lane lease, connects, re-applies the committed data-type union and
last RFC 8887 push state, and yields `Established`. Connection sessions
ignore the maintenance gate.

| Event | Ends the session as |
|---|---|
| Handshake, re-enable, ping or frame error | `Failed`, with its classified `PushStream` error |
| Setup timeout, EOF, pong timeout | `Lost` |
| Stop or account shutdown | `Stopped` |

Every session failure is classified and returned to the engine, which owns
the 1s to 60s backoff from `ReconnectPolicy`; the provider never chooses retry
versus give-up or sleeps after a failure. Only actual messages yield
`Healthy` and reset the backoff; every successfully read frame reports
`Healthy`. The keepalive probes silent links after 120s, bounding the pong by
the 30s setup timeout. `ReconnectPolicy` is public configuration on the
factory.

### Routing

An `EmailPush` is new mail in one account and routes as that account's Email
state change would, collapsing into a same-block Email or EmailDelivery entry
rather than emitting a second hint. A `CalendarAlert` reports a reminder, not
a data change, so it emits no hint: an enterprise user expects the reminder,
not a full account repoll.

Routing uses the open-time `PushRouting` snapshot, a view over the same
registry `Arc`:

| Change | Target |
|---|---|
| Primary Email, EmailDelivery | The Email cursor |
| Primary Mailbox | The Mailbox cursor |
| Primary Thread | No cursor |
| Unknown primary type | Broad invalidation |
| Seeded foreign Email | That account's one Folder cursor |
| Unseeded account, foreign Mailbox or Thread | Ignored |
| Unknown payload | Broad invalidation, then continue |

### Subscriptions

Subscribe, unsubscribe, close and reconciliation take three locks in one
order: subscriptions, enabled union, push state. The desired union is
reapplied on every new connection, and the next connection recomputes
eligibility after a failed frame. There is no broadcast adapter or terminal
latch.

- A handle is `jmap-ws-<32 hex>`, 128 random bits (a failed entropy source is
  `Internal`). bifrost-sync retries an orphaned handle against whichever
  instance of the account is current, so a per-instance counter would let a
  replacement mint the orphan's string. An unsubscribe of an unknown handle
  is `Ok` before any other lock or frame.
- The account door checks push availability and closure before judging
  scopes. Push without the WebSocket capability is a whole-request
  `Unsupported`. An empty request on an open, push-capable account is
  malformed.
- The account filters departed shares, and the inner layer maps the remaining
  scopes to push data types. A departed share, a folder id without a
  foreign-account separator, or a scope with no push data type is refused on
  its own lane; reachable scopes in the same request are kept. If every scope
  is refused, `push_subscribe` returns one refusal per position with no
  handle and sends no push update: an enterprise user expects those scopes
  shown as unwatched while the account stays usable. Cursor descriptions
  advertise no strategy for a departed share.
- `subscribe` and `unsubscribe` commit the union on `WebSocketNotConnected`
  or `WebSocketSend`. The first means no session has connected yet. The
  second retires the socket. The next connection applies the committed set.
- Each handle records its accepted scopes. Withdrawal marks a scope
  ineligible and wakes the live lane; the type union shrinks only when its
  last eligible scope is withdrawn, and hints for an ineligible scope are
  suppressed even when a sibling still needs the type. Restoring a scope
  makes its subscriptions eligible again, so an enterprise user regaining a
  shared folder gets notifications without resubscribing.

### Close

`close()` marks the account closed on its first poll, before taking the three
locks, so a subscribe already holding them finishes and is then disabled,
and a later subscriber sees the flag and is refused `AccountClosed` before it
can re-enable push. The disable is bounded by
`ReconnectPolicy::connect_timeout`, because a sink write parks indefinitely on
a half-open socket and would block the engine's reopen; an unsubscribe that
times out is not a close failure, since the server drops the subscription
with the connection. Close joins no reader: the engine drains its push
sessions before closing a replaced account and drops a session that outlives
the drain bound. Account teardown is on
[account.md](account.md#close-and-reopen).
