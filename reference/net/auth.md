# Credentials and token refresh

The credential vocabulary every protocol shares, the `TokenSource` contract,
how a credential becomes an `Authorization` header, the OAuth single-flight
refresher with its fallback and backoff, the coordinated and static sources,
non-blocking snapshots, and how a target 401 is recovered. Per-hop credential selection is in
[routing.md](routing.md#hop-policy).

## Credentials and stream TLS vocabulary

`credentials::Credentials` holds a password plus username, or an OAuth
identity plus a live `TokenSource`; SMTP, IMAP and submission alias it.
`HttpCredentials` is `Credentials<()>`, HTTP Basic or identity-free bearer
input, shared by both DAV clients and the DAV dispatcher; the default
`Credentials<String>` keeps a SASL identity. `Debug` never formats token
sources. Every password is a `bifrost_sasl::Secret`, which zeroizes and
redacts even when formatted alone, and constructors can move existing
zeroizing allocations without a plain `String`.

Net-core depends on SASL for secret storage; SASL has no net dependency, so
token sources live above SASL and pull no transport into it. DAV coordinates
its source on attachment, while stream protocols look up per connect and
translate token errors themselves.

`credentials::TlsMode` is `Implicit`, `StartTls` or `None`. Its
`port_for(TlsService)` is the single default-port table: IMAP 993 or 143,
SMTP relay 25, submission 587, LMTP 24, ManageSieve 4190. A configured port
always wins. It does not replace SMTP's connector parameters or
opportunistic upgrade policy.

`AccessToken` wraps `Zeroizing<String>`; its `Debug` shows only length and
expiry. `AccessToken::from_zeroizing` moves an existing zeroizing allocation
in without a plain copy.

## Authorization header framing

`authorization.rs` in bifrost-net builds both `Authorization` values, for the
request pipeline, DAV, JMAP and the JMAP WebSocket upgrade:

| Function | Refuses | Error |
|---|---|---|
| `bearer_authorization(&AccessToken)` | an empty token, whitespace at either end, control and non-ASCII characters | `InvalidRequest` with the field `authorization`: `Request(Malformed)` |
| `basic_authorization(username, password)` | a colon in the username, control characters in either | `CredentialUnusable`: `Authentication(CredentialUnusable)`, `Unsent` |

A credential must never be left out of a request instead. The 401 that answers
such a request would read as a refusal of a credential the server never saw,
and send a user to sign in again. The kinds follow
[Local refusals](../error-model.md#local-refusals).

Bearer checks what an HTTP field can carry, not the narrower RFC 6750 token
syntax, so the server judges an unusual opaque token. A server would read a
leading space as part of the separator, and judge another token than the one
net recorded as sent.

Basic follows RFC 7617 section 2. A server splits the login at the first colon,
and would read the username `a:b` as the user `a`. An empty username or
password is allowed, since services accept an API key in one of them.

The request loop frames a token when it resolves it, before it queues for a
claim or quota, so a refusal can't end as a retryable timeout. An expired token
that can't be framed gets the one further lookup that any expired token gets.
Net doesn't force a refresh for an unframeable token: no server refused it. When
the token turns bad after an answered attempt, the refusal keeps that attempt
([errors.md](errors.md#attempt-history)).

The values are marked sensitive, and their storage is wiped on drop.
`RequestBuilder::authorization(value)` sends one in place of the account
bearer. `RequestBuilder::header` copies the text and loses both properties.

## OAuth single-flight

`OAuthRefresher` runs `Empty` to `Refreshing` to `Fresh`. The first `token()`
from `Empty` drives the refresh; concurrent callers register a oneshot in
`Refreshing.waiters` and wait. Success caches the token, refresh time and
any claims challenge the source used.
Failure fans an `Arc<Error>` to every waiter, since `Error` is not `Clone`.
The driver is spawned apart from the requesting task, so cancelling the
request that started it neither poisons the state nor strands waiters.
The driver owns a drop guard before its first poll. If the runtime drops
the driver, the guard ends its flight. An unexpired fallback is restored and
answers ordinary waiters, as after a [transient failure](#freshness).
Otherwise the state is `Empty`. The remaining reply channels close outside
the lock. A later `install` changes the generation, so
an old driver cannot cancel a newer flight. The state mutex is synchronous
so cleanup works during shutdown. No caller holds it across an await.

`Error::RefreshFailed { retry_after, source: Arc<Error> }` keeps transient
failures distinct: `Network` and `Timeout` survive as themselves, and a token
endpoint 401 or 403 maps to `AuthLost`. A 429 or 503 from the issuer stores
the receipt-anchored hint ([errors.md](errors.md#retry-after-hints)); only
actual waits cap it. A driver that drops its sender unanswered (cancelled,
panicked, runtime shutting down) gives them `RefreshFailed` with
`Error::Cancelled`, which maps to `Retry(AfterAuthRefresh)`. As `AuthLost` it
would tell the engine a shutdown race means the user must reauthorize.
Token-source failures from `current()` pass through the request loop
unchanged.

Each issuer refresh runs in its own root span
([observability.md](observability.md#request-telemetry)), since it serves
every waiter.

## Freshness

A token is refreshed proactively:

- **With an issuer `expires_at`**: 60s before expiry.
- **Without one** (opaque): once older than `max_age`, default
  `DEFAULT_TOKEN_MAX_AGE` (55 min, a 5 min margin under the usual 60 min
  issuer lifetime). `AccountSpec::token_max_age` sets it and
  `attach_account` applies it with `OAuthRefresher::with_max_age`. Treating
  opaque tokens as fresh until a 401 would cost every expiry a failed
  request.

Every instant the refresher compares is on the Tokio clock: `refreshed_at`,
`refresh_not_before` and `Backoff::retry_at` are `tokio::time::Instant`, and
the expiry is lifted with `Instant::from_std` at comparison (`token_expiry`).
`AccessToken::expires_at` stays a `std::time::Instant` so callers mint tokens
from any clock; the two share a timeline. On the Tokio clock, paused-time
tests can drive the proactive and max-age windows as well as the backoff.

When a proactive refresh displaces a cached token with a known expiry,
`Refreshing` keeps it as a fallback. A transient failure restores and
returns it while still valid, and defers the next proactive attempt by 30s so
an issuer outage does not cost one refresh call per request; expiry
overrides the delay. Terminal authentication failures never use the
fallback.

## Backoff

A failure with no usable fallback enters error backoff: calls in the quiet
interval return the shared typed failure without contacting the issuer, one
caller drives the next attempt at the boundary, and success resets the
escalation. It bounds the issuer call rate, not the failures: every request
in the interval still fails, locally.

| Failure | Interval | Why |
|---|---|---|
| transient | 1s, doubling per consecutive failure to 60s | a blip costs at most 1s; a long outage settles at one call per minute per account |
| issuer 401 or 403, or `AuthLost` from the source | 60s at once | re-asking cannot help, and hammering a refusing IdP gets the account blocked |
| proxy refusal | 60s, for both the fallback deferral and the backoff | the proxy will refuse again |

Forced refreshes obey the error backoff; the state decides, not the caller.
They skip the proactive deferral after a fallback restore, because a target
401 is new evidence the kept token is dead: it starts one issuer call, and a
failure enters the backoff. A call that would cross a proxy that already
refused the credential fails locally at the latch
([routing.md](routing.md#the-proxy-latch)).
`OAuthRefresher::clear_proxy_rejection` clears a cached proxy refusal while
keeping a usable fallback, unrelated failures and in-flight coordination.

## Target 401 recovery

A 401 from the target forces one refresh, on a budget separate from
`max_attempts`. The request passes the token it used back to the refresher.
For an ordinary 401, if another request already replaced it, the refresher
returns the newer token while usable (unexpired, or younger than `max_age`
if opaque). This includes the fallback of a flight in progress. A second 401 is `AuthLost`
with `Acknowledged` state and the 401 as final response.

A target 401 for the token a flight would fall back to removes that fallback
for the whole flight, whether the 401 caller started or joined it. A failing
issuer call then reports its failure instead of handing everyone the token
the origin just rejected, which the 401 request would spend on its single
retry and report as `AuthLost`: a reauthorization prompt for an issuer
outage or a proxy refusal. A bare forced refresh with no rejected token is no
evidence against the cached one: ordinary callers keep the fallback, but the
forcing caller gets the failure.

A Bearer `insufficient_claims` 401 calls
`TokenSource::refresh_with_claims(used, &challenge)`. Override it to request
`challenge.claims()` silently so the user can keep working without a sign-in
prompt. The hook also sees a defect if net can't decode the challenge.
The default calls `refresh_if_unchanged`. If the replacement expires before
dispatch, net renews it with the same challenge.

`OAuthRefresher` runs one issuer call at a time. A challenged request can
reuse a flight, a usable replacement or a fallback only for an equal
`ClaimsChallenge` (same decoded text or same defect). After a different
flight succeeds, the waiter checks again and starts or joins a matching
flight. Ordinary callers can use either kind of token. Issuer failures and
backoff still apply across challenges.

Net forgets the challenge on redirect when it resets the auth budget.
If the retry is refused
without its own challenge, or the refresh fails with `AuthLost`, the
`AuthLost` keeps the remembered challenge; a transient refresh failure stays
itself. The projection reads it into `AuthCause::ReauthorizationRequired {
challenge }` on every 401, and on a 403 only where
`StatusPolicy::claims_challenge_on_403` opts in (Graph), since elsewhere it
would promote a permission refusal to an account-wide sign-in.

`OAuthRefresher::install(token)` puts a token obtained outside the refresh
path, such as a sign-in that met a claims challenge, ahead of everything:
waiters get it, backoff clears, and an install generation fences the flight
already out so it publishes neither token nor backoff. A resource can refuse
an unexpired token, and only a target 401 evicts one, so a 403 or `$batch`
claims challenge would otherwise keep getting the refused token.

## Coordinated sources

`coordinate(Arc<dyn TokenSource>)` returns a `CoordinatedTokenSource` with
the default max age; `CoordinatedTokenSource::with_max_age` sets another.
`AccountNet` stores this admitted type; `AccountSpec` is the raw input.
`as_source()` lets other protocol legs share the exact cache through
trait-object APIs. DAV stores the same handle behind its credential-origin
gate and selects it through its hop policy, with account bearer injection
off.

`TokenSource::is_coordinating()` is false by default and true for
`OAuthRefresher` and `StaticTokenSource`, which `attach_account` keeps
unwrapped so several attachments share one cache. An `OAuthRefresher`'s own
max age wins over `AccountSpec::token_max_age`. Wrapping a
`StaticTokenSource` would hide later `set` updates behind a snapshot. Do not
nest refreshers by hand: the outer proactive refresh calls the inner forced
one and can cost an extra issuer exchange.

`AccountNet::bearer()` reads the same coordinator for non-HTTP wire paths.
JMAP keeps a coordinating source across reopens and shares it between HTTP
and WebSocket; its WebSocket setup has the JMAP timeout, a User-Agent, one
rejected-token-aware 401 retry, the Net's proxy and TLS trust, and refuses
redirects. Coordinating sources given to Graph and Google are kept by
attachment too.

`StaticTokenSource` is for callers that hand over minted tokens and rotate
them out of band. It is an `Arc<RwLock<AccessToken>>`: `set` replaces the
token, `token()` reads it, and `refresh()` equals `current()` because there
is no refresh material, so the next call sees a rotation.

## Token snapshots

`TokenSource::snapshot()` returns `Result<TokenSnapshot, Error>` without
refreshing, polling async work or waiting for a lock. The states are
`Usable(AccessToken)`, `RefreshRequired` and `Contended`; the default is
`RefreshRequired`, which assumes nothing about polling a source outside a
runtime. Blocking SMTP uses it. `OAuthRefresher` uses `try_lock` with its
normal freshness and deferral rules, and active backoff returns the typed
source error; empty, stale and refreshing states need async resolution.
`StaticTokenSource` uses `try_read` and needs async resolution for an expired
token. A snapshot never starts a refresh driver.

`TokenSnapshot::contention_account_error(protocol, operation)` maps only
`Contended` to transient authentication unavailability, without transport
cause or attempt evidence, so a busy cache retries rather than reauthorizes.
`token_source_account_error` is the one classifier for a failed lookup
through `current` or `snapshot`; IMAP, ManageSieve and SMTP stamp only
protocol and operation, and the caller's context adds the rest. It keeps an
issuer outage on retry and real credential loss on reauthorization.
