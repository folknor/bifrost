# Transport construction and account attachment

How a `Net` is built, which shared client an account joins, and how an
`AccountNet` registration is attached, moved and released. Also the module
map, the scripted `Dispatch` seam, and physical-session admission across
account opens. The shared two-tier model is in
[net.md "Two-tier handle"](../net.md#two-tier-handle).

## Module map

The two crates split their modules as follows:

```text
crates/net/src/
  lib.rs           re-exports, including every net-core module
  config.rs        NetConfig + with_root_cert
  net.rs           Net + AccountNet; shared clients; attach/detach;
                   download_stream; connect_tunnel
  exchange.rs      Hop transitions + RequestDeadline
  request.rs       RequestBuilder, responses, Dispatch seam, exchange loop
  request/
    admission.rs   credentials, provider holds, claims and rate debits
    response.rs    delivery, status retries, 401 recovery and redirects
  redirect.rs      FollowRedirects, RedirectPolicy, classify_redirect
  proxy.rs         ProxyConfig, routing snapshot, CONNECT, proxy latch
  hold.rs          shared hold registry (values in net-core)
  concurrency.rs   ConcurrencyLimit
  rate.rs          RateLimitGovernor + HostBucket
  registry_key.rs  HoldKey, LimitKey, QuotaScope
  retry.rs         RetryPolicy
  server_clock.rs  server clock readings from the Date of answers
  wire.rs          straumr pools, single-attempt HTTP and error mapping
  upload.rs        exact-sized UploadBody + admission-aware header clock
  pagination.rs    check_next walk admission
  resumable.rs     UploadDriver chunk windows
  status_line.rs   HTTP status-line parsing
  url.rs           path-component and query-value encoders
  trace.rs         per-exchange W3C trace context
  telemetry.rs     request span, attempt events, metrics
  test_support.rs  scripted dispatcher (feature test-support)

crates/net-core/src/
  account_error.rs conversion to bifrost-types AccountError
  attempt.rs       AttemptLedger, RequestEvidence, CommitEvidence
  auth.rs          TokenSource, OAuthRefresher, StaticTokenSource,
                   CoordinatedTokenSource
  claims.rs        Bearer insufficient_claims challenge parsing
  bandwidth.rs     BandwidthMeter, AccountMeter, MeterSink(Handle)
  budget.rs        BandwidthBudget, BandwidthRegistry, Reservation
  credentials.rs   Credentials, TlsMode, TlsService
  error.rs         Error, FinalResponse, cap_status_body
  hold.rs          HoldDeadline, HoldKind, Held
  http_status.rs   StatusPolicy + classify_status
  metered_stream.rs MeteredStream
  precedence.rs    work-class queue ordering
  tls.rs           shared TLS connector and stream adapters
  retry_after.rs   Retry-After parsing anchored at receipt
```

## Configuration ownership

`NetConfig` has only client-instance settings: pool sizing, keepalive, the
connection setup timeout, proxy routing, TLS trust and the optional trace
recorder. `AccountSpec` has request behavior:

- response-header and body inactivity timeouts, optional execution budget
- User-Agent and the buffered-body ceiling
- redirect policy, retry policy, rate declarations, concurrency limit
- token source and token max age, trusted origins

Request timeout overrides are stored as explicit inherit, unbounded and
bounded states. Account priority is stored as `Priority`, with no integer
decoding. `AccountSpec::token_source` is optional: `Some` is wrapped in the
single-flight refresher at attach time ([auth.md](auth.md#coordinated-sources));
`None` is an account without bearer authentication, whose requests opt out
with `without_bearer_auth()`. Leaving bearer auth enabled without a token
source fails locally as `InvalidRequest` before dispatch.

`Net::new` returns `Error::InvalidRequest` for invalid TLS, explicit proxy or
pool settings. These map to `Request(Malformed)`.

## Shared clients and TLS trust

`bifrost_net::tls` re-exports the net-core TLS module. `TlsConnector` wraps
straumr-tls and accepts DNS names and bare IP addresses. Its builder selects
platform roots, extra roots, client identity, minimum version (TLS 1.2 or
1.3), certificate policy and Extended Master Secret policy. `connect` and
`connect_blocking` wrap caller-owned streams. Callers set the deadline.

A connector with neither platform roots nor extra roots still builds. It
trusts nobody, so every handshake that checks certificates fails as one with
an unknown issuer. A Net whose platform trust cannot be read relies on this to
exist and refuse each request with the reason.

The connector starts from straumr's public client policy, which decides
more than the builder exposes:

- Ed25519 and P-521 are not accepted, as a server's key or a client
  identity's. Use RSA of at least 2048 bits, P-256 or P-384.
- A client identity that could not be used fails when the identity or the
  connector is built, not in the handshake: a leaf that may not sign, or a
  certificate signed with SHA-1 that is not self-signed.
- Over TLS 1.2 a client certificate is sent only if the server listed the
  algorithms its chain is signed with, self-signed certificates aside. An
  ECDSA certificate from an RSA authority is withheld from a server that
  lists only ECDSA.
- No session is resumed. Every connection does a full handshake.
- With file-based or explicit roots, a stapled OCSP response that is
  unreadable or refused rules out the certificate it belongs to. A server
  can fail for that alone. With system trust on Windows and macOS the
  platform judges a staple that straumr cannot verify.
- An HTTPS request to a host name that TLS cannot verify, such as one with a
  label that ends in a hyphen, is `InvalidRequest` before any dial, and is
  not retried. A WebSocket upgrade opens its tunnel first and reports a TLS
  failure. An underscore is accepted, since internal networks have such
  hosts.

`NetConfig::root_certs` adds `tls::RootCertificate` values to platform trust.
Use `from_der` or `from_pem` and chain `with_root_cert` for each private CA.
`dangerous_accept_invalid_certs` bypasses verification for fixtures.
`require_extended_master_secret` defaults to true. Set it to false only for
a deployment with TLS 1.2 peers that lack RFC 7627 support.
`is_extended_master_secret_required` recognizes that HTTP refusal, including
through attempt history. For upgrade handshakes use the same method on
`tls::TlsError`.

Every account on a Net shares its TLS connector. HTTP offers HTTP/2 with
HTTP/1.1 fallback over TLS and uses HTTP/1.1 for cleartext. The HTTPS proxy
and origin each authenticate with the Net's policy. The direct pool and
each proxy pool allow 1024 origins, 1024 live connections, 256 connections
per host and 128 streams per HTTP/2 connection. The default idle timeout
of 60s allows reuse across a burst of mail opens and frees sockets between
infrequent polls. A zero idle timeout or idle count disables reuse. A zero ping interval disables keepalives at HTTP/2.

`Net::shared_default()` is a process-wide `OnceLock<Net>` from
`NetConfig::default()`, the registration target for protocol constructors
that need a `Net` without making the caller thread one through.
`Net::shared_for_tls(accept_invalid_certs)` returns it or
`shared_accepting_invalid_certs()`, so at most two shared clients exist, one
per trust class, and they share governor, meter, bandwidth registry and hold
registry. Applications that need a custom `NetConfig` call `Net::new` and
pass the result to the protocol clients.

On a host whose trust store cannot be loaded (no CA bundle, an unreadable
`SSL_CERT_FILE`), the shared constructors return a `Net` that refuses every
request and tunnel with `InvalidRequest` and the reason, where `Net::new`
returns that error itself. A user expects the account to show the problem,
not the client to crash. Such a `Net` is not kept: the next call reads the
store again, and so does attaching an account to a `Net` that refuses, for
the factories that hold on to theirs. Reopening the account after a repair
is enough. The reason is in the support diagnostics of the `AccountError`.

JMAP attaches each account to the `Net` supplied through
`JmapAccountFactory::with_net`, or else to `Net::shared_for_tls`. Its
`accept_invalid_certs` therefore governs HTTP as well as its WebSocket
transport. Discarding the flag for HTTP would make a self-signed deployment
fail every HTTP request while its WebSocket succeeded. Google factories use
the shared default. CalDAV and CardDAV attach through `bifrost-dav-core`'s
`DavDispatch` with no token source, because their per-request `HopPolicy`
selects credentials after origin admission ([routing.md](routing.md#hop-policy)).

## Registration and release

Each `Net::attach_account` assigns a monotone token to one registration.
`AccountNet::detach()` releases that token, one meter attachment and only
the host references that registration owns. The last clone does the same
on drop. Releasing an absent token does nothing, so an old handle cannot
detach a replacement under the same id. Without a handle,
`Net::detach_account(id)` releases the oldest registration for that id.

`AccountTransport::open(id, defaults)` lets a protocol factory accept
either kind of transport. A parent `Net` calls `defaults(&id)` for a fresh
`AccountSpec` on each open. An existing `AccountNet` skips the defaults and
shares one registration for the first engine id across all clones. Opening
another id returns `None`, even through the opened handle itself.
Each clone keeps its own tracing host.

When the first open supplies a different id, net transfers the registration.
For a direct handoff outside a factory, call
`account.transfer_registration(new_id)`. This consumes the handle.
The same id keeps the original owner. A different id has these effects:

- Net retires the source token and registers the same hosts under a fresh
  token. Even a transfer back to the original id leaves old clones unable
  to detach the current owner. The governor keeps its reference counts.
- The meter transfers one attachment count. The new handle shares the
  complete request policy and starts at the source's current priority.
- New admissions use the destination bandwidth budget. Outstanding grants
  stay with the source budget after its handle drops.
- A stale source gives the destination an inert meter and no token. It
  cannot acquire another registration's counters or release its hosts.

Net takes the registration lock before the meter lock for changes to
tokens and meter counts. It caches the `AccountMeter` before publishing a
registration. After the final detach, the cached handle keeps a counter
snapshot while new lookups return zero.

## Dispatch seam and test support

The request loop sends through a crate-private `Dispatch` trait. Production
uses `straumr_http::Client`. Tests install a scripted dispatcher that
consumes the same upload reader and returns in-process responses or typed
transport errors. That covers retry, authentication, redirect, range, metering and
cancellation without sockets. `Dispatch::dial` owns the raw TCP dial beneath
`connect_tunnel` (the origin when routed directly, the proxy otherwise). It
is a required method, so a double that replaces `send` cannot inherit a path
to a socket. `ScriptedDispatch` records each dial and consumes the next
stream staged with `push_upgrade_stream`; an empty queue returns
`ConnectionRefused`.

The `test-support` feature publishes the double as
`bifrost_net::test_support`: `Canned` (one wire outcome: a buffered or
streamed response, a body that fails or stalls, a transport error, or no
answer), `ScriptedDispatch`, the `canned`, `canned_owned` and
`canned_with_headers` constructors, and the `scripted_net` and
`scripted_account` builders. Consumers enable it as a dev-dependency. The
trait stays private. Scripted Nets default to direct routing so tests never
read desktop settings or fetch a proxy script. Set an explicit proxy to
exercise routing. Scripted accounts share the default TLS connector within
a test process. Scripted connectors skip the platform store and use only
the roots you supply in `NetConfig::root_certs`.

Account crates cannot construct a `Response`, so without this double each
grew its own above `AccountNet` and re-derived the status contract, where a
mis-derivation hides live defects. Scripting at the wire puts the production
retry budget, `Retry-After` handling, rate permit, redirect walk and meter
between script and assertion. Two facts a script author must know, pinned in
`tests/test_support_seam.rs`:

- By default every 4xx and 5xx becomes `Err`; a 2xx or passed-through 3xx is
  `Ok(Response)`. Only `statuses_as_data` selects more statuses for the
  response path.
- An exhausted script panics rather than falling through to the network.

`ScriptedDispatch::yielding` inserts one yield before each answer and pairs
with `peak_in_flight()` to measure a caller's fan-out bound; the yield keeps
concurrent legs outstanding together. It is a separate constructor because
that interleaving is observable. Both DAV crates pin their multiget
concurrency with it. `ScriptedDispatch::responding` answers from a callback
that receives an owned `RequestSnapshot` and returns a future of a `Canned`,
for protocols that echo request ids or route on the body. The request is
recorded at arrival; the callback runs after the body is read with no
dispatcher lock held, so it may read `requests()` and wait on a test gate.
`remaining()` is 0 for it and `extend()` panics. JMAP scripts every test
through it.

Request snapshots record the exact body size hint and the emitted byte count
separately; the dispatcher checks they agree and checks an explicit
`Content-Length` against the emitted bytes. It does not synthesize
`Content-Length`. Production passes the exact reader length to
`straumr_http::Body::tokio` for framing.
Outcomes are consumed at arrival under the snapshot lock, even when the
dispatch is later cancelled.

## Session admission across incarnations

`BandwidthRegistry::session_budget` supplies a physical-session semaphore
keyed by account id. Factories sharing a registry share it across opens. The
first live owner fixes its capacity (at least one); changing it requires
every old owner and transport tail to exit. Weak registry entries do not pin
budgets, but owned permits do. Callers cancel their own waiters and never
close the shared semaphore.

The IMAP factory acquires capacity before connecting its primed session and
hands the permit to the driver at spawn, so failed and cancelled opens keep
capacity for a surviving driver tail. Later pool dials use the same
semaphore, and a pool's close cancels only its own waiters, so it cannot
poison the next incarnation's admission. Reconnect reserves its permit
before retiring anything: a spare permit directly, else by having a live
pool retire one parked or returned member, oldest pool first. Checked-out
and push sessions are untouched. Admission times out without closing pools,
which keep serving if replacement fails. An enterprise user expects
reconnect to honor the provider's session limit too.

`BandwidthRegistry::session_state` associates typed protocol coordination
state with the same account id and live semaphore; IMAP keeps its admission
mutex, ordered weak pool list and registration notification there, so
distinct factories can reclaim parked sessions from one budget. State must
not own the semaphore or anything owning it: entries hold state strongly and
are pruned after the weak semaphore expires, on a later lookup.
Coordination ends at permit handoff, before connect and discovery;
registration can proceed during another admission's capacity wait and wakes
it. Dropped pool registrations are pruned on the next open, and in-flight
reclaim waiters keep only pool internals, so they cannot pin the pool owner.
IMAP bounds its coordination-lock wait and final permit wait by the command
timeout and reports a retryable `Unsent` transport timeout when capacity
cannot be recovered.
`session_state` returns `SessionStateError` when the semaphore is not
registered for that account in this registry, leaving state unchanged.
