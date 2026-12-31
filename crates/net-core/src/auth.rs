//! OAuth bearer-token plumbing with single-flight refresh.
//!
//! The token source is a trait so different OAuth flows (refresh
//! token, device code, service-account JWT) can share one bearer
//! pipeline. `OAuthRefresher` coordinates concurrent refresh
//! attempts behind one `std::sync::Mutex` so N in-flight requests
//! do not trigger N independent refreshes.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
#[cfg(test)]
use std::time::SystemTime;
use std::time::{Duration, Instant};

use bifrost_types::{AccountFuture, ClaimsChallenge, RetryHint};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use crate::error::{Error, FinalResponse};

/// Default age at which a token without an `expires_at` is treated as
/// stale enough to refresh. Typical OAuth access tokens have a 60-min
/// TTL; refreshing at 55 min leaves a 5-min safety margin without
/// burning the issuer's quota on every request. Wired through
/// `OAuthRefresher::with_max_age` so callers can lengthen or shorten
/// it.
pub const DEFAULT_TOKEN_MAX_AGE: Duration = Duration::from_secs(55 * 60);
const PROACTIVE_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(30);
/// First quiet interval after a refresh failure that left no usable
/// cached token. Short on purpose: the common case is a blip, and the
/// engine's recovery latency is bounded by how soon the next attempt
/// may run.
const FAILED_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Ceiling for the doubling applied to consecutive transient failures.
/// An outage therefore costs at most one issuer call per minute per
/// account instead of one per second for its whole duration.
const MAX_FAILED_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Quiet interval after a failure the issuer answered authoritatively:
/// a 401/403 from the token endpoint, or an `AuthLost` the source
/// raised itself. Retrying at the transient cadence cannot help - the
/// credential needs human repair - and can get the account throttled
/// or blocked at the IdP, so these skip the escalation and start at
/// the ceiling.
const TERMINAL_REFRESH_RETRY_DELAY: Duration = MAX_FAILED_REFRESH_RETRY_DELAY;

/// Quiet interval to impose after a refresh failure.
///
/// `consecutive` counts this failure, so the first is 1. Transient
/// failures double from `FAILED_REFRESH_RETRY_DELAY` and clamp at
/// `MAX_FAILED_REFRESH_RETRY_DELAY`; any success resets the count.
fn failed_refresh_delay(consecutive: u32, terminal: bool) -> Duration {
    if terminal {
        return TERMINAL_REFRESH_RETRY_DELAY;
    }
    let shift = consecutive.saturating_sub(1).min(u32::BITS - 1);
    FAILED_REFRESH_RETRY_DELAY
        .saturating_mul(1_u32.checked_shl(shift).unwrap_or(u32::MAX))
        .min(MAX_FAILED_REFRESH_RETRY_DELAY)
}

/// Result of inspecting a token cache without refreshing or waiting for a lock.
#[derive(Debug)]
#[non_exhaustive]
pub enum TokenSnapshot {
    /// Cached token usable under this source's freshness policy.
    Usable(AccessToken),
    /// Async resolution is required, or this source has no snapshot support.
    RefreshRequired,
    /// The cache state is temporarily locked by another caller.
    Contended,
}

impl TokenSnapshot {
    /// Classify temporary local cache contention without inventing a wire failure.
    /// A busy credential cache should retry, never ask the user to sign in again.
    pub fn contention_account_error(
        &self,
        protocol: bifrost_types::Protocol,
        operation: bifrost_types::AccountOperation,
    ) -> Option<bifrost_types::AccountError> {
        use bifrost_types::{AccountErrorBuilder, AuthCause, DiagnosticText, PrimaryCause};
        if !matches!(self, Self::Contended) {
            return None;
        }
        Some(
            AccountErrorBuilder::new(PrimaryCause::Auth(AuthCause::RefreshTransient))
                .protocol(protocol)
                .operation(operation)
                .text(DiagnosticText::support_only(
                    "OAuth token cache is busy; retry when ready",
                ))
                .try_build()
                .expect("valid local credential contention"),
        )
    }
}

/// Source of OAuth bearer tokens. Implementations are responsible for
/// holding the refresh token (or whatever provider-specific material
/// is needed) and exchanging it for a fresh access token.
///
/// `current()` returns the cached token; `refresh()` forces a network
/// round-trip and returns the freshly minted token.
///
/// Traffic an implementation performs against the OAuth issuer is neither
/// METERED nor CAPPED by this crate, and that is a disclosed exclusion rather
/// than a hole. A `TokenSource` is shared by the HTTP, IMAP and SMTP paths and
/// owns arbitrary provider-specific exchange machinery, so bifrost-net cannot
/// count its wire bytes without replacing this abstraction with an
/// HTTP-specific request model - which changes a published consumer-implemented
/// contract. `reference/net/admission.md` "Bandwidth meter" states the
/// exclusion; do not re-file it as missing coverage.
///
/// A source serves ONE principal for its lifetime: a refresh or a `set` may
/// replace the token, never the user it authenticates. Switching user is a
/// new source and a reopen of the account. Account crates read the
/// authenticated identity once at open and bind caller page cursors to it,
/// so a source that changed principal under an open handle would let one
/// user's saved position be continued as another's.
pub trait TokenSource: Send + Sync + 'static {
    /// Whether this source owns its token-cache semantics and must be kept as
    /// the shared source of truth. Attachments preserve coordinating sources;
    /// raw provider adapters receive an OAuth refresher.
    fn is_coordinating(&self) -> bool {
        false
    }

    /// Inspect the cache synchronously without starting refresh work, polling
    /// futures, or waiting for locks. Known source failures remain typed errors.
    /// The safe default requires async resolution: even a single poll of an
    /// arbitrary `current()` future may spawn work and require a runtime.
    fn snapshot(&self) -> Result<TokenSnapshot, Error> {
        Ok(TokenSnapshot::RefreshRequired)
    }

    /// Return the currently cached access token. Implementations must
    /// be cheap; a hot path through `RequestBuilder::send` may call
    /// this once per request.
    fn current(&self) -> AccountFuture<Result<AccessToken, Error>>;

    /// Force a network round-trip to mint a new access token. Called
    /// by `OAuthRefresher` under its single-flight lock or by the
    /// 401-retry path. Implementations must not coalesce internally;
    /// the refresher handles single-flighting.
    ///
    /// The default claims path can also reach this method. Return a token
    /// obtained by a concurrent sign-in if it satisfies the challenge.
    fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>>;

    /// Refresh only if `used` is still the token this source exposes.
    ///
    /// The default preserves the behavior of simple token sources. A
    /// coordinating cache overrides this to collapse concurrent 401s:
    /// once one request has replaced the rejected token, later requests
    /// reuse that replacement instead of contacting the issuer again.
    fn refresh_if_unchanged(
        &self,
        _used: AccessToken,
    ) -> AccountFuture<Result<AccessToken, Error>> {
        self.refresh()
    }

    /// Silently acquire a replacement for `used` after a Bearer
    /// `insufficient_claims` challenge. Pass the decoded request from
    /// [`ClaimsChallenge::claims`] to the issuer if supported. A defect
    /// means the resource asked for claims but supplied no usable value.
    /// Keep tenant policy out of logs. Return [`Error::AuthLost`] if the
    /// user must sign in interactively.
    ///
    /// Sources without claims support keep their ordinary 401 handling.
    fn refresh_with_claims(
        &self,
        used: AccessToken,
        _challenge: &ClaimsChallenge,
    ) -> AccountFuture<Result<AccessToken, Error>> {
        self.refresh_if_unchanged(used)
    }
}

/// A token source admitted through the shared coordination policy.
///
/// Clone this handle across protocol legs to share refresh work and backoff.
/// Raw providers get one refresher; live caches retain their own policy.
#[derive(Clone)]
pub struct CoordinatedTokenSource(Arc<dyn TokenSource>);

/// Coordinate a provider using the default opaque-token maximum age.
#[must_use]
pub fn coordinate(source: Arc<dyn TokenSource>) -> CoordinatedTokenSource {
    CoordinatedTokenSource::with_max_age(source, DEFAULT_TOKEN_MAX_AGE)
}

impl CoordinatedTokenSource {
    /// Admit a provider with an explicit maximum age for opaque tokens.
    /// Existing coordinators keep their own policy.
    #[must_use]
    pub fn with_max_age(source: Arc<dyn TokenSource>, max_age: Duration) -> Self {
        // Preserve custom caches and StaticTokenSource's live out-of-band
        // rotation. Blindly wrapping every source would hide later set() calls.
        if source.is_coordinating() {
            Self(source)
        } else {
            Self(Arc::new(OAuthRefresher::new(source).with_max_age(max_age)))
        }
    }

    /// Share this coordinator with an API accepting a token-source trait object.
    #[must_use]
    pub fn as_source(&self) -> &Arc<dyn TokenSource> {
        &self.0
    }
}

impl std::ops::Deref for CoordinatedTokenSource {
    type Target = Arc<dyn TokenSource>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// An OAuth access token. The bytes are held in a `Zeroizing<String>`
/// so the buffer is wiped on drop. The `Debug` impl redacts the bytes;
/// only the expiry hint and a fingerprint length are surfaced.
pub struct AccessToken {
    /// Opaque bearer-token bytes. Wrapped in `Zeroizing` to scrub the
    /// allocation on drop. Access goes through `as_str`.
    secret: Zeroizing<String>,
    /// Absolute deadline at which the server is expected to reject
    /// the token. `None` for opaque tokens without a TTL hint, in
    /// which case the refresher falls back to the 401 path.
    expires_at: Option<Instant>,
}

/// Mutable in-memory token source for clients whose caller supplies
/// already-minted access tokens. `refresh()` returns the current token
/// because there is no refresh material inside bifrost-net for this
/// shape.
#[derive(Debug, Clone)]
pub struct StaticTokenSource {
    token: Arc<RwLock<AccessToken>>,
}

impl StaticTokenSource {
    /// Build a static source from raw bearer bytes and an optional
    /// expiry deadline.
    #[must_use]
    pub fn new(secret: impl Into<String>, expires_at: Option<Instant>) -> Self {
        Self::from_token(AccessToken::new(secret, expires_at))
    }

    /// Build a static source from an existing access-token wrapper.
    #[must_use]
    pub fn from_token(token: AccessToken) -> Self {
        Self {
            token: Arc::new(RwLock::new(token)),
        }
    }

    /// Replace the currently exposed token.
    pub fn set(&self, token: AccessToken) {
        *self.token.write().expect("static token lock poisoned") = token;
    }

    /// Snapshot the current token.
    pub fn token(&self) -> AccessToken {
        self.token
            .read()
            .expect("static token lock poisoned")
            .clone()
    }
}

impl TokenSource for StaticTokenSource {
    fn is_coordinating(&self) -> bool {
        // This RwLock is the live token cache. Wrapping it would snapshot a
        // token that an external auth service can later replace with `set`.
        true
    }

    fn snapshot(&self) -> Result<TokenSnapshot, Error> {
        match self.token.try_read() {
            Ok(token)
                if token_expiry(&token)
                    .is_some_and(|expiry| tokio::time::Instant::now() >= expiry) =>
            {
                Ok(TokenSnapshot::RefreshRequired)
            }
            Ok(token) => Ok(TokenSnapshot::Usable(token.clone())),
            Err(std::sync::TryLockError::WouldBlock) => Ok(TokenSnapshot::Contended),
            Err(std::sync::TryLockError::Poisoned(_)) => Err(Error::Network {
                message: "static token lock poisoned".to_owned(),
                transmission_state: bifrost_types::TransmissionState::Unsent,
                source: None,
            }),
        }
    }

    fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
        let token = Arc::clone(&self.token);
        Box::pin(async move { Ok(token.read().expect("static token lock poisoned").clone()) })
    }

    fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
        self.current()
    }
}

impl AccessToken {
    /// Build an `AccessToken` from raw bytes and an optional absolute
    /// expiry deadline.
    #[must_use]
    pub fn new(secret: impl Into<String>, expires_at: Option<Instant>) -> Self {
        Self {
            secret: Zeroizing::new(secret.into()),
            expires_at,
        }
    }

    /// Build an `AccessToken` by moving an existing zeroizing allocation.
    #[must_use]
    pub fn from_zeroizing(secret: Zeroizing<String>, expires_at: Option<Instant>) -> Self {
        Self { secret, expires_at }
    }

    /// Borrow the bearer token as a string slice. Callers must not
    /// log or persist this value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.secret
    }

    /// Move resolved token bytes into another zeroizing credential buffer.
    pub fn into_zeroizing(self) -> Zeroizing<String> {
        self.secret
    }

    /// Absolute expiry deadline, if the token issuer supplied a TTL.
    #[must_use]
    pub fn expires_at(&self) -> Option<Instant> {
        self.expires_at
    }
}

impl Clone for AccessToken {
    fn clone(&self) -> Self {
        Self {
            secret: Zeroizing::new((*self.secret).clone()),
            expires_at: self.expires_at,
        }
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact the bearer bytes. Surface only metadata that does
        // not enable replay if the log sink is compromised.
        f.debug_struct("AccessToken")
            .field("secret", &"<redacted>")
            .field("len", &self.secret.len())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Single-flight access-token cache built on top of a `TokenSource`.
///
/// The state machine: `Fresh { token, refreshed_at }` is the steady
/// state; on either a proactive expiry check or a forced refresh, the
/// state transitions to `Refreshing { waiters }` and exactly one
/// spawned task drives the network call. Concurrent callers register a
/// oneshot receiver in `waiters` and await. The spawned driver is
/// deliberate: if the first caller is cancelled mid-refresh, the state
/// still resolves to `Fresh` or `Empty` instead of stranding future
/// callers behind a stale `Refreshing` entry.
pub struct OAuthRefresher {
    /// Underlying provider hooked up at construction.
    source: Arc<dyn TokenSource>,
    /// Shared state behind the single-flight lock.
    state: Arc<Mutex<RefreshState>>,
    /// Maximum age for a cached token without an `expires_at` hint.
    /// Past this age the refresher proactively refreshes instead of
    /// waiting for a server 401. Defaults to `DEFAULT_TOKEN_MAX_AGE`
    /// (55 min) and is tunable via `with_max_age`.
    max_age: Duration,
    /// Consecutive no-fallback refresh failures, shared by every handle
    /// onto this refresher. Drives the escalating quiet interval; reset
    /// to zero by any successful refresh so a recovered issuer is back
    /// to the one-second floor immediately.
    consecutive_failures: Arc<AtomicU32>,
    // Records the cause of Fresh's deferral without changing the public
    // RefreshState shape. Read and written only with the state lock held.
    proxy_deferred: Arc<AtomicBool>,
    /// Bumped by `install`. A refresh flight records it when it takes the
    /// driver role and publishes nothing if it changed, so a flight that
    /// started before the consumer installed a token cannot overwrite it.
    /// Read and written only with the state lock held.
    generation: Arc<AtomicU64>,
}

// The cache owns the reply channels, so losing the driver alone would
// leave every waiter parked forever. Arm this before spawning, even for
// shutdown before the first poll. Cleanup cannot rely on a live executor.
struct RefreshDriver {
    cache: OAuthRefresher,
    generation: u64,
    armed: bool,
}

impl RefreshDriver {
    async fn run(mut self, request: Option<(AccessToken, Arc<ClaimsChallenge>)>) {
        let source = &self.cache.source;
        let result = match request {
            Some((used, challenge)) => source.refresh_with_claims(used, &challenge).await,
            None => source.refresh().await,
        };
        self.cache
            .complete_refresh(self.generation, result, &mut self.armed);
    }
}

impl Drop for RefreshDriver {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.cache.lock_state();
        // An explicit install may already have answered our waiters and
        // started a different flight. Leave its token and waiters alone.
        if self.cache.generation.load(Ordering::Relaxed) != self.generation
            || !matches!(*state, RefreshState::Refreshing { .. })
        {
            return;
        }
        let RefreshState::Refreshing {
            waiters, fallback, ..
        } = std::mem::replace(&mut *state, RefreshState::Empty)
        else {
            return;
        };
        self.cache.proxy_deferred.store(false, Ordering::Relaxed);
        // Losing the task says no more about the cached token than a failed
        // issuer call does, so keep it on the same terms. The lost call may
        // have spent a single-use refresh token, which leaves this one as all
        // the user has until they sign in again.
        let kept = fallback.filter(|(token, _, _)| is_unexpired(token));
        let token = kept.as_ref().map(|(token, _, _)| token.clone());
        if let Some((token, refreshed_at, claims)) = kept {
            *state = RefreshState::Fresh {
                token,
                claims,
                refreshed_at,
                refresh_not_before: Some(
                    tokio::time::Instant::now() + PROACTIVE_REFRESH_RETRY_DELAY,
                ),
            };
        }
        drop(state);
        // Wake callers outside the lock. Dropping a sender unanswered calls
        // for a retry, without asking the user to sign in again.
        for waiter in waiters {
            if let Some(token) = &token
                && !waiter.wants_new_token
            {
                let _ = waiter.tx.send(Ok(Some(token.clone())));
            }
        }
    }
}

impl OAuthRefresher {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, RefreshState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Build a refresher around the given token source. The initial
    /// state is `Empty` - no cached token, no in-flight refresh. The
    /// first `token()` call transitions to `Refreshing` and drives
    /// the network round-trip itself; concurrent callers join the
    /// `waiters` list. The prior draft initialized to
    /// `Refreshing { waiters: [] }` which left no way to distinguish
    /// "refresh in progress" from "first caller hasn't claimed the
    /// refresher role yet" - a naive `token()` impl would park
    /// callers as waiters forever.
    #[must_use]
    pub fn new(source: Arc<dyn TokenSource>) -> Self {
        Self {
            source,
            state: Arc::new(Mutex::new(RefreshState::Empty)),
            max_age: DEFAULT_TOKEN_MAX_AGE,
            consecutive_failures: Arc::new(AtomicU32::new(0)),
            proxy_deferred: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Override the proactive-refresh max-age for tokens without an
    /// `expires_at` hint. Defaults to `DEFAULT_TOKEN_MAX_AGE`.
    #[must_use]
    pub fn with_max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Current proactive-refresh max-age for tokens without an
    /// `expires_at` hint.
    #[must_use]
    pub fn max_age(&self) -> Duration {
        self.max_age
    }

    /// Return the current access token, refreshing if the cached copy
    /// is within the proactive-refresh window or absent.
    ///
    /// Single-flights concurrent refresh attempts. The first caller
    /// to find the state empty or stale transitions the state to
    /// `Refreshing`, registers itself as a waiter, and spawns the
    /// refresh driver. Concurrent callers register a oneshot receiver
    /// and await.
    pub async fn token(&self) -> Result<AccessToken, Error> {
        self.token_inner(false, None, None).await
    }

    /// Force a fresh token, bypassing the proactive-refresh window.
    /// Called by the 401-retry path. Itself single-flighted on the
    /// same lock: a forced refresh while another refresh is in
    /// flight registers as a waiter on the existing refresh rather
    /// than launching a second network round-trip.
    pub async fn force_refresh(&self) -> Result<AccessToken, Error> {
        self.token_inner(true, None, None).await
    }

    /// Refresh after a target 401 only while the rejected token is still
    /// current. If another request already replaced it, return that newer
    /// token without another issuer call.
    pub async fn force_refresh_if_unchanged(
        &self,
        used: &AccessToken,
    ) -> Result<AccessToken, Error> {
        self.token_inner(true, Some(used), None).await
    }

    // Serialize issuer calls even for distinct challenges. Spending the
    // only 401 retry on an unrelated flight's token could force an avoidable
    // sign-in. After that flight succeeds, compete for the next flight under
    // the same lock. Errors and explicit installs still answer every waiter.
    async fn token_inner(
        &self,
        force: bool,
        rejected: Option<&AccessToken>,
        claims: Option<Arc<ClaimsChallenge>>,
    ) -> Result<AccessToken, Error> {
        loop {
            if let Some(token) = self.refresh_once(force, rejected, claims.as_ref()).await? {
                return Ok(token);
            }
        }
    }

    async fn refresh_once(
        &self,
        force: bool,
        rejected: Option<&AccessToken>,
        claims: Option<&Arc<ClaimsChallenge>>,
    ) -> Result<Option<AccessToken>, Error> {
        // Lifetime block: snapshot the state, decide the path, drop
        // the guard before any `.await`.
        let (rx, generation) = 'decision: {
            let mut state = self.lock_state();
            let fallback = match &mut *state {
                RefreshState::Fresh {
                    token,
                    refreshed_at,
                    refresh_not_before,
                    ..
                } if !force
                    && (!needs_refresh(token, *refreshed_at, self.max_age)
                        || refresh_is_deferred(token, *refresh_not_before)) =>
                {
                    // Steady state: cached token is fresh enough.
                    return Ok(Some(token.clone()));
                }
                RefreshState::Fresh {
                    token,
                    refreshed_at,
                    claims: cached,
                    ..
                } => {
                    let rejected_cached = rejected.is_some_and(|r| r.secret == token.secret);
                    // A 401 for an older token: the cached one replaced it.
                    // Hand it back only while it is still usable - an expired
                    // replacement would spend the caller's one auth retry and
                    // report a false AuthLost - otherwise refresh.
                    if rejected.is_some()
                        && !rejected_cached
                        && (claims.is_none() || claims == cached.as_ref())
                        && token_is_usable(token, *refreshed_at, self.max_age)
                    {
                        return Ok(Some(token.clone()));
                    }
                    // Only a target 401 for exactly this token proves it
                    // unusable. A bare forced refresh keeps it as the
                    // fallback for ordinary callers; the forcing caller
                    // itself is answered with the failure (see `Waiter`).
                    (!rejected_cached).then(|| (token.clone(), *refreshed_at, cached.clone()))
                }
                RefreshState::Backoff { error, retry_at }
                    if tokio::time::Instant::now() < *retry_at =>
                {
                    return Err(arc_err_to_error(Arc::clone(error)));
                }
                RefreshState::Empty | RefreshState::Backoff { .. } => None,
                RefreshState::Refreshing {
                    waiters,
                    fallback,
                    claims: active,
                } => {
                    // A request whose 401 rejected the very token this flight
                    // would restore on failure proves that fallback unusable
                    // for every waiter: drop it, so a failing issuer call
                    // reports its failure instead of handing the rejected
                    // token back to be spent on a second 401 (a false
                    // AuthLost, a reauthorization prompt for what was an
                    // issuer outage or a proxy refusal). Dropped at join, so it
                    // holds even if this waiter is cancelled. A 401 for an
                    // older token takes a usable fallback at once, as the
                    // `Fresh` arm does.
                    if let Some(rejected) = rejected
                        && let Some((token, refreshed_at, cached)) = fallback
                    {
                        if rejected.secret == token.secret {
                            *fallback = None;
                        } else if (claims.is_none() || claims == cached.as_ref())
                            && token_is_usable(token, *refreshed_at, self.max_age)
                        {
                            return Ok(Some(token.clone()));
                        }
                    }
                    let (tx, rx) = oneshot::channel();
                    waiters.push(Waiter {
                        tx,
                        wants_new_token: force,
                        recheck: claims.is_some() && claims != active.as_ref(),
                    });
                    break 'decision (rx, None);
                }
            };
            let (tx, rx) = oneshot::channel();
            *state = RefreshState::Refreshing {
                waiters: vec![Waiter {
                    tx,
                    wants_new_token: force,
                    recheck: false,
                }],
                fallback,
                claims: claims.cloned(),
            };
            (rx, Some(self.generation.load(Ordering::Relaxed)))
        };
        let Some(generation) = generation else {
            tracing::debug!(
                target: "bifrost.net.auth",
                forced = force,
                after_rejection = rejected.is_some(),
                "joined an in-flight token refresh"
            );
            return wait_for_refresh(rx).await;
        };
        let driver = RefreshDriver {
            cache: self.clone_handle(),
            generation,
            armed: true,
        };

        let request = rejected
            .zip(claims)
            .map(|(used, challenge)| (used.clone(), Arc::clone(challenge)));
        use tracing::Instrument as _;
        // The flight serves every waiter that joins it, whatever
        // trace each came from, so its span is a root of its own and
        // never a child of the request that happened to start it.
        let span = tracing::info_span!(
            target: "bifrost.net.auth",
            parent: None,
            "bifrost.net.token_refresh",
            forced = force,
            after_rejection = rejected.is_some(),
            outcome = tracing::field::Empty,
        );
        tracing::debug!(
            target: "bifrost.net.auth",
            forced = force,
            after_rejection = rejected.is_some(),
            "starting a token refresh"
        );
        tokio::spawn(driver.run(request).instrument(span));
        wait_for_refresh(rx).await
    }

    fn complete_refresh(
        &self,
        generation: u64,
        result: Result<AccessToken, Error>,
        armed: &mut bool,
    ) {
        let mut state = self.lock_state();
        // No await remains. Disarm under the lock before a later refresh
        // can reuse this generation.
        *armed = false;
        // A token installed while this flight was out supersedes it: its
        // waiters were answered with the installed token, and its result -
        // success or failure - must not replace that token or start a
        // backoff in front of it.
        if self.generation.load(Ordering::Relaxed) != generation {
            return;
        }
        // We were the driver. Whatever state we left behind in
        // `Refreshing` must be replaced; pull the waiters out before
        // installing the new `Fresh` or rolling back to `Empty`.
        self.proxy_deferred.store(false, Ordering::Relaxed);
        let (waiters, fallback, claims) = match std::mem::replace(&mut *state, RefreshState::Empty)
        {
            RefreshState::Refreshing {
                waiters,
                fallback,
                claims,
            } => (waiters, fallback, claims),
            // The only way this can happen is if a second driver
            // claimed the role concurrently, which the single-flight
            // protocol forbids. Defensive.
            _ => (Vec::new(), None, None),
        };

        match result {
            Ok(token) => {
                self.consecutive_failures.store(0, Ordering::Relaxed);
                *state = RefreshState::Fresh {
                    token: token.clone(),
                    claims,
                    refreshed_at: tokio::time::Instant::now(),
                    refresh_not_before: None,
                };
                drop(state);
                refresh_ended("refreshed", None, 0);
                for waiter in waiters {
                    let _ = waiter.tx.send(Ok((!waiter.recheck).then(|| token.clone())));
                }
            }
            Err(err) => {
                let terminal = is_terminal_auth_error(&err);
                // A proxy refusing CONNECT with 407 does not end the cached
                // token (a route that bypasses the proxy may still serve it),
                // but every retry re-sends the rejected proxy password, so
                // both the fallback deferral and the backoff take the
                // terminal pacing rather than the short proactive retry.
                // This paces one coordinator; it is not a latch.
                let proxy_rejected = err.is_proxy_authentication_refusal();
                let can_fallback = !terminal
                    && fallback
                        .as_ref()
                        .is_some_and(|(token, _, _)| is_unexpired(token));
                if can_fallback {
                    self.proxy_deferred.store(proxy_rejected, Ordering::Relaxed);
                    let (token, refreshed_at, claims) =
                        fallback.expect("fallback was checked as present");
                    *state = RefreshState::Fresh {
                        token: token.clone(),
                        claims,
                        refreshed_at,
                        refresh_not_before: Some(
                            tokio::time::Instant::now()
                                + if proxy_rejected {
                                    TERMINAL_REFRESH_RETRY_DELAY
                                } else {
                                    PROACTIVE_REFRESH_RETRY_DELAY
                                },
                        ),
                    };
                    drop(state);
                    refresh_ended("failed_kept_token", Some(&err), 0);
                    // Ordinary callers keep the remaining token lifetime. A
                    // caller that forced a refresh asked for a NEW token and
                    // gets the failure, not the one it already had.
                    let shared = Arc::new(err);
                    for waiter in waiters {
                        let answer = if waiter.wants_new_token {
                            Err(Arc::clone(&shared))
                        } else {
                            Ok(Some(token.clone()))
                        };
                        let _ = waiter.tx.send(answer);
                    }
                    return;
                }
                let consecutive = self
                    .consecutive_failures
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                let shared = Arc::new(err);
                *state = RefreshState::Backoff {
                    error: Arc::clone(&shared),
                    retry_at: tokio::time::Instant::now()
                        + failed_refresh_delay(consecutive, terminal || proxy_rejected),
                };
                drop(state);
                refresh_ended(
                    if terminal {
                        "failed_terminal"
                    } else {
                        "failed"
                    },
                    Some(&shared),
                    consecutive,
                );

                for waiter in waiters {
                    let _ = waiter.tx.send(Err(Arc::clone(&shared)));
                }
            }
        }
    }

    /// Underlying token source. Exposed so call sites that already
    /// hold a refresher can fall through to the source for paths
    /// where single-flighting is not appropriate.
    #[must_use]
    pub fn source(&self) -> &Arc<dyn TokenSource> {
        &self.source
    }

    fn clone_handle(&self) -> Self {
        Self {
            source: Arc::clone(&self.source),
            state: Arc::clone(&self.state),
            max_age: self.max_age,
            consecutive_failures: Arc::clone(&self.consecutive_failures),
            proxy_deferred: Arc::clone(&self.proxy_deferred),
            generation: Arc::clone(&self.generation),
        }
    }

    /// Clear a cached proxy authentication refusal on the user's retry.
    ///
    /// Call after clearing the issuer transport's proxy latch with
    /// `bifrost_net::Net::clear_proxy_rejections` and before reattaching with this
    /// refresher so the user can retry immediately after fixing the proxy.
    /// The next lookup applies the normal token freshness policy.
    /// A usable fallback token and other issuer failures retain their policy.
    /// A refresh already in flight continues under single-flight coordination.
    pub async fn clear_proxy_rejection(&self) {
        let mut state = self.lock_state();
        match &mut *state {
            RefreshState::Backoff { error, .. } if error.is_proxy_authentication_refusal() => {
                *state = RefreshState::Empty;
                self.consecutive_failures.store(0, Ordering::Relaxed);
            }
            RefreshState::Fresh {
                refresh_not_before, ..
            } if self.proxy_deferred.swap(false, Ordering::Relaxed) => {
                *refresh_not_before = None;
            }
            _ => {}
        }
    }

    /// Make `token` the cached token every request through this refresher
    /// uses next, ahead of any refresh already in flight.
    ///
    /// For a token the consumer obtained outside the refresh path: after a
    /// claims challenge (`RemediationAction::Reauthorize` with a challenge),
    /// the token the sign-in returned. The resource may have refused a token
    /// that is still unexpired, and only a 401 evicts that from the cache, so
    /// without this a 403 or a `$batch` subresponse challenge would keep
    /// being answered with the refused token. Waiters on an in-flight refresh
    /// receive `token`, and that flight's result is discarded when it lands.
    /// Any backoff is cleared.
    pub async fn install(&self, token: AccessToken) {
        let mut state = self.lock_state();
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.proxy_deferred.store(false, Ordering::Relaxed);
        let previous = std::mem::replace(
            &mut *state,
            RefreshState::Fresh {
                token: token.clone(),
                claims: None,
                refreshed_at: tokio::time::Instant::now(),
                refresh_not_before: None,
            },
        );
        drop(state);
        if let RefreshState::Refreshing { waiters, .. } = previous {
            for waiter in waiters {
                let _ = waiter.tx.send(Ok(Some(token.clone())));
            }
        }
    }
}

// `OAuthRefresher` is itself a `TokenSource` so call sites can
// freely substitute a refresher for a raw token source. `current()`
// returns the cached token (refreshing only if stale); `refresh()`
// forces a network round-trip.
//
// Attachments recognize this coordinator and preserve its cache and policy.
// Manually nesting refreshers still forces the inner proactive refresh through
// refresh(), bypassing its fresh-cache check and causing an issuer exchange.
impl TokenSource for OAuthRefresher {
    fn is_coordinating(&self) -> bool {
        true
    }

    fn snapshot(&self) -> Result<TokenSnapshot, Error> {
        // Never drive token_inner here: an empty or stale cache would spawn a
        // refresh task, panicking on a blocking caller without a runtime.
        let state = match self.state.try_lock() {
            Ok(state) => state,
            // As in `lock_state`: a poisoned lock is free, not busy forever.
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(TokenSnapshot::Contended),
        };
        match &*state {
            RefreshState::Fresh {
                token,
                refreshed_at,
                refresh_not_before,
                ..
            } if !needs_refresh(token, *refreshed_at, self.max_age)
                || refresh_is_deferred(token, *refresh_not_before) =>
            {
                Ok(TokenSnapshot::Usable(token.clone()))
            }
            RefreshState::Backoff { error, retry_at }
                if tokio::time::Instant::now() < *retry_at =>
            {
                Err(arc_err_to_error(Arc::clone(error)))
            }
            _ => Ok(TokenSnapshot::RefreshRequired),
        }
    }

    fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
        // Clone the source-bearing fields so the returned future is
        // `'static`. The trait return is `Pin<Box<...>>` for dyn
        // safety; we don't capture `&self`.
        let me = self.clone_handle();
        Box::pin(async move { me.token().await })
    }

    fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
        let me = self.clone_handle();
        Box::pin(async move { me.force_refresh().await })
    }

    fn refresh_if_unchanged(&self, used: AccessToken) -> AccountFuture<Result<AccessToken, Error>> {
        let me = self.clone_handle();
        Box::pin(async move { me.force_refresh_if_unchanged(&used).await })
    }

    fn refresh_with_claims(
        &self,
        used: AccessToken,
        challenge: &ClaimsChallenge,
    ) -> AccountFuture<Result<AccessToken, Error>> {
        let me = self.clone_handle();
        let challenge = Arc::new(challenge.clone());
        Box::pin(async move { me.token_inner(true, Some(&used), Some(challenge)).await })
    }
}

// None wakes a waiter whose claims still require a separate issuer call.
type FlightResult = Result<Option<AccessToken>, Arc<Error>>;

/// Record how one issuer refresh ended, once per flight, on the flight's
/// `bifrost.net.token_refresh` span (current while the driver runs). The
/// error is named by its typed kind only: issuer text may quote a token.
fn refresh_ended(outcome: &'static str, error: Option<&Error>, consecutive_failures: u32) {
    tracing::Span::current().record("outcome", outcome);
    match error {
        None => tracing::debug!(target: "bifrost.net.auth", outcome, "token refresh ended"),
        Some(error) => tracing::warn!(
            target: "bifrost.net.auth",
            outcome,
            error = error.kind_name(),
            consecutive_failures,
            "token refresh failed"
        ),
    }
    #[cfg(feature = "metrics")]
    metrics::counter!("bifrost_net_token_refreshes_total", "outcome" => outcome).increment(1);
}

async fn wait_for_refresh(
    rx: oneshot::Receiver<FlightResult>,
) -> Result<Option<AccessToken>, Error> {
    match rx.await {
        Ok(Ok(t)) => Ok(t),
        Ok(Err(e)) => Err(arc_err_to_error(e)),
        // The driver dropped its sender without answering: its task was
        // cancelled, it panicked, or the runtime is shutting down.
        //
        // This says nothing about the credential. Reporting `AuthLost`
        // here - which `account_error.rs::auth_lost` maps
        // unconditionally to `Authentication(ReauthorizationRequired)`
        // and thence to the terminal `RecoveryClass::AuthLost` - told
        // the engine the user must re-authorize because a task went
        // away. `RefreshFailed` carries it as
        // `Authentication(RefreshTransient)` into
        // `Retry(AfterAuthRefresh)`, which is what a lost driver
        // actually warrants: ask again.
        Err(_) => Err(Error::RefreshFailed {
            retry_after: None,
            source: Arc::new(Error::Cancelled),
        }),
    }
}

/// Has the cached token aged past the proactive-refresh threshold?
///
/// Two branches:
///
/// 1. Issuer supplied an `expires_at`: refresh 60 s before that
///    instant. Standard proactive-refresh window.
/// 2. No `expires_at` (opaque tokens without a TTL hint): refresh
///    when the cached token is older than `max_age`. The previous
///    behaviour treated such tokens as fresh indefinitely and waited
///    for a server 401, which leaked latency into every request that
///    happened to coincide with the server-side expiry.
fn needs_refresh(
    token: &AccessToken,
    refreshed_at: tokio::time::Instant,
    max_age: Duration,
) -> bool {
    let now = tokio::time::Instant::now();
    if let Some(expires_at) = token_expiry(token) {
        let window = Duration::from_secs(60);
        let deadline = expires_at.checked_sub(window).unwrap_or(expires_at);
        return now >= deadline;
    }
    // Opaque token: fall back to the configured max-age.
    now.saturating_duration_since(refreshed_at) >= max_age
}

/// Whether a cached token can still be presented: unexpired when the issuer
/// gave an expiry, younger than `max_age` when it did not.
fn token_is_usable(
    token: &AccessToken,
    refreshed_at: tokio::time::Instant,
    max_age: Duration,
) -> bool {
    let now = tokio::time::Instant::now();
    match token_expiry(token) {
        Some(expires_at) => now < expires_at,
        None => now.saturating_duration_since(refreshed_at) < max_age,
    }
}

fn refresh_is_deferred(token: &AccessToken, not_before: Option<tokio::time::Instant>) -> bool {
    not_before.is_some_and(|not_before| tokio::time::Instant::now() < not_before)
        && is_unexpired(token)
}

/// Whether the issuer gave `token` an expiry that is still ahead.
fn is_unexpired(token: &AccessToken) -> bool {
    token_expiry(token).is_some_and(|expires_at| tokio::time::Instant::now() < expires_at)
}

/// A token's issuer-supplied expiry on the tokio clock.
///
/// `AccessToken::expires_at` is published as a `std::time::Instant` and
/// stays that way - callers mint tokens from whatever clock they have.
/// Every comparison the refresher makes against it happens on the tokio
/// clock, so that `tokio::time::pause` / `advance` moves the
/// proactive-refresh and fallback windows in tests instead of leaving
/// them pinned to real time. The two clocks share a timeline
/// (`tokio::time::Instant` wraps a `std::time::Instant`), so the
/// conversion is exact and production behavior is unchanged.
fn token_expiry(token: &AccessToken) -> Option<tokio::time::Instant> {
    token.expires_at().map(tokio::time::Instant::from_std)
}

/// Convert an `Arc<Error>` (the wrapper that lets us fan one refresh
/// failure out to N waiters) back into a fresh owned `Error`. We
/// cannot move out of the `Arc` because waiters may still hold
/// references; instead we project by variant.
///
/// True auth failures (`AuthLost`) map straight through; the caller's
/// downstream classification stays the same. A `Status` from a token
/// endpoint with a 401 or 403 indicates the refresh token itself was
/// rejected and is also an auth-terminal condition.
///
/// Every other failure (`Network`, `Timeout`, `Tls`, etc.) is
/// transient from the consumer's point of view; collapsing them into
/// `AuthLost` would discard the retry-vs-give-up distinction the
/// engine needs. We preserve them inside
/// `RefreshFailed { retry_after, source }` so the caller can either
/// pattern-match on the inner variant for a retry decision or treat
/// the wrapper as a single "refresh failed" class.
fn arc_err_to_error(err: Arc<Error>) -> Error {
    if let Error::AuthLost {
        final_response,
        claims,
        ..
    } = err.as_ref()
    {
        return Error::AuthLost {
            transmission_state: None,
            final_response: final_response.clone(),
            claims: claims.clone(),
        };
    }
    if let Error::Status {
        code,
        body,
        headers,
        retry_after,
    } = err.as_ref()
        && (*code == http::StatusCode::UNAUTHORIZED || *code == http::StatusCode::FORBIDDEN)
    {
        return Error::AuthLost {
            transmission_state: None,
            final_response: Some(FinalResponse {
                status: *code,
                headers: headers.clone(),
                body: body.clone(),
                retry_after: *retry_after,
            }),
            claims: None,
        };
    }
    Error::RefreshFailed {
        retry_after: retry_after_hint(err.as_ref()),
        source: err,
    }
}

/// Whether a token-source failure is the issuer refusing for good: an
/// `AuthLost`, or a 401 or 403 from the token endpoint.
#[must_use]
pub fn is_terminal_auth_error(err: &Error) -> bool {
    matches!(err, Error::AuthLost { .. })
        || matches!(
            err,
            Error::Status { code, .. }
                if *code == http::StatusCode::UNAUTHORIZED
                    || *code == http::StatusCode::FORBIDDEN
        )
}

/// Whether `err` ends in a response the server sent, whose own hint (or lack
/// of one) is the answer. Only a failure WITHOUT such a response - a
/// timeout, a local refusal - borrows an earlier attempt's hint.
fn ends_in_response(err: &Error) -> bool {
    matches!(
        err,
        Error::Status { .. }
            | Error::RateLimited { .. }
            | Error::RetryBudgetExhausted {
                final_response: Some(_),
                ..
            }
    )
}

fn retry_after_hint(err: &Error) -> Option<RetryHint> {
    match err {
        // A terminal response decides even when it carries no hint: a hinted
        // 503 retried into an unhinted final one has no server wait left.
        Error::AttemptHistory { source, .. } if ends_in_response(source) => {
            retry_after_hint(source)
        }
        Error::AttemptHistory { source, evidence } => retry_after_hint(source)
            .or_else(|| evidence.attempts().iter().rev().find_map(retry_after_hint)),
        Error::LocalHold { evidence, .. } => {
            evidence.attempts().iter().rev().find_map(retry_after_hint)
        }
        Error::RateLimited { final_response } => final_response.retry_after,
        Error::Status {
            code, retry_after, ..
        } if *code == http::StatusCode::TOO_MANY_REQUESTS
            || *code == http::StatusCode::SERVICE_UNAVAILABLE =>
        {
            *retry_after
        }
        // The terminal response's own hint, not the history's last entry:
        // the history holds only responses that HAD a hint, so a hinted 503
        // followed by an unhinted final one would hand back the stale one.
        Error::RetryBudgetExhausted {
            final_response: Some(response),
            ..
        } => response.retry_after,
        Error::RetryBudgetExhausted {
            retry_after_history,
            ..
        } => retry_after_history.last().copied(),
        Error::RefreshFailed {
            retry_after,
            source,
        } => (*retry_after).or_else(|| retry_after_hint(source)),
        _ => None,
    }
}

/// Internal state of `OAuthRefresher`. Wrapped in a `Mutex` so the
/// `Empty -> Refreshing`, `Fresh -> Refreshing`, and
/// `Refreshing -> Fresh` transitions are atomic.
#[non_exhaustive]
pub enum RefreshState {
    /// Initial state: no cached token, no in-flight refresh. The
    /// first `token()` call registers a waiter and starts the driver.
    Empty,
    /// A refresh failed without a usable fallback. Calls fail fast
    /// with the shared error until one short retry interval elapses,
    /// after which exactly one caller becomes the next driver.
    Backoff {
        /// Failure returned to callers during the quiet interval.
        error: Arc<Error>,
        /// Earliest instant at which another issuer call may start.
        retry_at: tokio::time::Instant,
    },
    /// Steady state. The cached token is valid and outside the
    /// proactive-refresh window.
    Fresh {
        /// Currently cached token.
        token: AccessToken,
        /// Challenge passed to the source when acquiring this token.
        claims: Option<Arc<ClaimsChallenge>>,
        /// Instant at which the cached token was minted, on the tokio
        /// clock so a paused-time test can drive the max-age window the
        /// same way it drives `Backoff::retry_at`.
        refreshed_at: tokio::time::Instant,
        /// Earliest next proactive refresh attempt after a transient
        /// failure. Forced refreshes ignore this deadline. Tokio clock,
        /// as above.
        refresh_not_before: Option<tokio::time::Instant>,
    },
    /// A refresh is in flight. The task that transitioned the state
    /// to `Refreshing` is driving the network call; concurrent
    /// callers append a oneshot sender to `waiters` and await. On
    /// success a waiter with different claims checks the cache again.
    ///
    /// Errors fan out via `Arc<Error>` because `crate::error::Error`
    /// is not `Clone` (it carries `Box<dyn std::error::Error>` and
    /// `Bytes` and a `HeaderMap`). Each waiter receives the same
    /// `Arc<Error>`; cloning the `Arc` is one refcount bump.
    Refreshing {
        /// Pending oneshot senders, one per waiting caller. The
        /// driving task is NOT in this list - it owns the refresh
        /// future directly.
        waiters: Vec<Waiter>,
        /// Challenge this issuer call is attempting to satisfy.
        claims: Option<Arc<ClaimsChallenge>>,
        /// Still-valid cached token displaced by the refresh. A transient
        /// refresh failure restores this entry so ordinary callers can use
        /// the remaining token lifetime. Absent once any caller of the
        /// flight reported a target 401 for exactly this token - that is
        /// evidence the cached credential is unusable - and never offered
        /// to a caller that forced a refresh.
        fallback: Option<(
            AccessToken,
            tokio::time::Instant,
            Option<Arc<ClaimsChallenge>>,
        )>,
    },
}

/// One caller parked on a refresh flight.
pub struct Waiter {
    tx: oneshot::Sender<FlightResult>,
    /// A forced caller cannot use a fallback that failed its cache check.
    wants_new_token: bool,
    /// The active flight did not request this waiter's claims.
    recheck: bool,
}

#[cfg(test)]
mod tests {
    mod telemetry;

    use super::*;
    use bytes::Bytes;
    use http::header::{HeaderMap, HeaderValue, WWW_AUTHENTICATE};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[test]
    fn synchronous_refresher_snapshot_never_starts_work_without_a_runtime() {
        let refresher = OAuthRefresher::new(Arc::new(StaticTokenSource::new("issuer", None)));
        assert!(matches!(
            refresher.snapshot().unwrap(),
            TokenSnapshot::RefreshRequired
        ));
        let mut state = refresher.state.try_lock().unwrap();
        *state = RefreshState::Fresh {
            token: AccessToken::new("cached", None),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };
        assert!(matches!(
            refresher.snapshot().unwrap(),
            TokenSnapshot::Contended
        ));
        drop(state);
        let TokenSnapshot::Usable(token) = refresher.snapshot().unwrap() else {
            panic!("fresh cache must resolve");
        };
        assert_eq!(token.as_str(), "cached");
        let mut state = refresher.state.try_lock().unwrap();
        *state = RefreshState::Fresh {
            token: AccessToken::new("expired", Some(Instant::now())),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };
        drop(state);
        assert!(matches!(
            refresher.snapshot().unwrap(),
            TokenSnapshot::RefreshRequired
        ));
        assert!(matches!(
            *refresher.state.try_lock().unwrap(),
            RefreshState::Fresh { .. }
        ));
    }

    #[test]
    fn synchronous_snapshot_preserves_backoff_auth_loss() {
        let refresher = OAuthRefresher::new(Arc::new(StaticTokenSource::new("issuer", None)));
        *refresher.state.try_lock().unwrap() = RefreshState::Backoff {
            error: Arc::new(Error::AuthLost {
                transmission_state: None,
                final_response: None,
                claims: None,
            }),
            retry_at: tokio::time::Instant::now() + Duration::from_secs(60),
        };
        assert!(matches!(refresher.snapshot(), Err(Error::AuthLost { .. })));
    }

    #[test]
    fn static_snapshot_distinguishes_contention_rotation_and_expiry() {
        let source = StaticTokenSource::new("first", None);
        let guard = source.token.write().unwrap();
        assert!(matches!(
            source.snapshot().unwrap(),
            TokenSnapshot::Contended
        ));
        drop(guard);
        source.set(AccessToken::new("second", None));
        let TokenSnapshot::Usable(token) = source.snapshot().unwrap() else {
            panic!("rotated token must resolve");
        };
        assert_eq!(token.as_str(), "second");
        source.set(AccessToken::new("expired", Some(Instant::now())));
        assert!(matches!(
            source.snapshot().unwrap(),
            TokenSnapshot::RefreshRequired
        ));
    }

    #[derive(Default)]
    struct ClaimsSource {
        calls: AtomicUsize,
    }

    impl TokenSource for ClaimsSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(AccessToken::new("ordinary", None)) })
        }

        fn refresh_with_claims(
            &self,
            used: AccessToken,
            challenge: &ClaimsChallenge,
        ) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let token = match (used.as_str(), challenge.claims()) {
                ("old", Ok("a")) => "for-a",
                ("old", Ok("b")) => "for-b",
                _ => "wrong-input",
            };
            Box::pin(async move { Ok(AccessToken::new(token, None)) })
        }
    }

    #[tokio::test]
    async fn claims_refresh_shares_only_matching_results_in_flight_and_cached() {
        let source = Arc::new(ClaimsSource::default());
        let cache = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        let old = AccessToken::new("old", None);
        cache.install(old.clone()).await;
        let a = ClaimsChallenge::new("a");
        let b = ClaimsChallenge::new("b");
        // On this runtime all four callers register before the driver runs.
        let (first, other, same, ordinary) = tokio::join!(
            biased;
            cache.refresh_with_claims(old.clone(), &a),
            cache.refresh_with_claims(old.clone(), &b),
            cache.refresh_with_claims(old.clone(), &a),
            cache.current(),
        );
        assert_eq!(first.unwrap().as_str(), "for-a");
        assert_eq!(same.unwrap().as_str(), "for-a");
        assert_eq!(ordinary.unwrap().as_str(), "for-a");
        assert_eq!(other.unwrap().as_str(), "for-b");
        let late = cache.refresh_with_claims(old.clone(), &b).await.unwrap();
        assert_eq!(late.as_str(), "for-b");
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        let different = cache.refresh_with_claims(old, &a).await.unwrap();
        assert_eq!(different.as_str(), "for-a");
        assert_eq!(source.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn claims_refresh_waits_for_an_ordinary_flight_before_asking_the_issuer() {
        use futures::FutureExt as _;

        let source = Arc::new(ClaimsSource::default());
        let cache = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        let old = AccessToken::new("old", None);
        cache.install(old.clone()).await;
        let mut ordinary = cache.refresh();
        assert!(ordinary.as_mut().now_or_never().is_none());
        let mut challenged = cache.refresh_with_claims(old, &ClaimsChallenge::new("a"));
        assert!(challenged.as_mut().now_or_never().is_none());
        assert_eq!(ordinary.await.unwrap().as_str(), "ordinary");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        assert_eq!(challenged.await.unwrap().as_str(), "for-a");
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    struct ControlledRefreshSource {
        calls: AtomicUsize,
        release_replacement: Arc<Notify>,
    }

    impl TokenSource for ControlledRefreshSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let release = Arc::clone(&self.release_replacement);
            Box::pin(async move {
                if call == 2 {
                    release.notified().await;
                }
                Ok(AccessToken::new(format!("token-{call}"), None))
            })
        }
    }

    /// A source whose second refresh parks until released, then succeeds
    /// with `token-2` or fails for good.
    struct ParkedSecondRefresh {
        calls: AtomicUsize,
        release: Arc<Notify>,
        fail: bool,
    }

    impl TokenSource for ParkedSecondRefresh {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let release = Arc::clone(&self.release);
            let fail = self.fail;
            Box::pin(async move {
                if call == 2 {
                    release.notified().await;
                    if fail {
                        return Err(Error::AuthLost {
                            transmission_state: None,
                            final_response: None,
                            claims: None,
                        });
                    }
                }
                Ok(AccessToken::new(format!("token-{call}"), None))
            })
        }
    }

    #[tokio::test]
    async fn an_installed_token_supersedes_a_refresh_already_in_flight() {
        for fail in [false, true] {
            let source = Arc::new(ParkedSecondRefresh {
                calls: AtomicUsize::new(0),
                release: Arc::new(Notify::new()),
                fail,
            });
            let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
            let rejected = refresher.token().await.expect("initial token");

            // A 401 starts a refresh flight that has not landed yet.
            let flight = refresher.clone_handle();
            let waiter =
                tokio::spawn(async move { flight.force_refresh_if_unchanged(&rejected).await });
            while source.calls.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }

            // The consumer signs in with the challenge's claims meanwhile.
            refresher.install(AccessToken::new("installed", None)).await;
            let answered = waiter
                .await
                .unwrap()
                .expect("waiter gets the installed token");
            assert_eq!(answered.as_str(), "installed", "fail={fail}");

            // The stale flight lands afterwards and must publish nothing:
            // neither its token nor a backoff in front of the installed one.
            source.release.notify_one();
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            let next = refresher.token().await.expect("installed token survives");
            assert_eq!(next.as_str(), "installed", "fail={fail}");
            assert_eq!(source.calls.load(Ordering::SeqCst), 2, "fail={fail}");
        }
    }

    #[tokio::test]
    async fn rejected_token_refresh_is_single_flight_and_cancellation_safe() {
        let source = Arc::new(ControlledRefreshSource {
            calls: AtomicUsize::new(0),
            release_replacement: Arc::new(Notify::new()),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        let rejected = refresher.token().await.expect("initial token");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        let first = refresher.clone_handle();
        let first_rejected = rejected.clone();
        let driver =
            tokio::spawn(async move { first.force_refresh_if_unchanged(&first_rejected).await });
        tokio::task::yield_now().await;

        let second = refresher.clone_handle();
        let second_rejected = rejected.clone();
        let waiter =
            tokio::spawn(async move { second.force_refresh_if_unchanged(&second_rejected).await });
        tokio::task::yield_now().await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);

        driver.abort();
        source.release_replacement.notify_one();
        let replacement = waiter
            .await
            .expect("waiter task")
            .expect("shared refresh succeeds");
        assert_eq!(replacement.as_str(), "token-2");

        let reused = refresher
            .force_refresh_if_unchanged(&rejected)
            .await
            .expect("stale 401 reuses replacement");
        assert_eq!(reused.as_str(), "token-2");
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            2,
            "a stale rejected token must not start another issuer call"
        );
    }

    struct FailingRefreshSource {
        calls: AtomicUsize,
    }

    struct RecoveringRefreshSource {
        calls: AtomicUsize,
        healthy: AtomicBool,
    }

    impl TokenSource for RecoveringRefreshSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let healthy = self.healthy.load(Ordering::SeqCst);
            Box::pin(async move {
                if healthy {
                    Ok(AccessToken::new("recovered", None))
                } else {
                    Err(Error::Network {
                        message: "issuer unavailable".to_owned(),
                        transmission_state: bifrost_types::TransmissionState::Unsent,
                        source: None,
                    })
                }
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_fallback_failure_is_throttled_and_retries_at_the_short_boundary() {
        let source = Arc::new(RecoveringRefreshSource {
            calls: AtomicUsize::new(0),
            healthy: AtomicBool::new(false),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);

        assert!(refresher.token().await.is_err());
        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        source.healthy.store(true, Ordering::SeqCst);
        tokio::time::advance(FAILED_REFRESH_RETRY_DELAY - Duration::from_millis(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(refresher.token().await.unwrap().as_str(), "recovered");
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    struct TerminalRefreshSource {
        calls: AtomicUsize,
    }

    impl TokenSource for TerminalRefreshSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(Error::Status {
                    code: http::StatusCode::UNAUTHORIZED,
                    body: Bytes::from_static(br#"{"error":"invalid_grant"}"#),
                    headers: HeaderMap::new(),
                    retry_after: None,
                })
            })
        }
    }

    /// Boundary table for the quiet interval. The first failure keeps
    /// the one-second floor so a blip costs almost no recovery latency;
    /// consecutive failures double so a long outage cannot be answered
    /// with one issuer call per second forever; the clamp is exact at
    /// the transition, not merely "eventually 60s".
    #[test]
    fn the_quiet_interval_escalates_from_one_second_and_clamps_at_a_minute() {
        assert_eq!(failed_refresh_delay(1, false), Duration::from_secs(1));
        assert_eq!(failed_refresh_delay(2, false), Duration::from_secs(2));
        assert_eq!(failed_refresh_delay(6, false), Duration::from_secs(32));
        assert_eq!(failed_refresh_delay(7, false), Duration::from_secs(60));
        assert_eq!(failed_refresh_delay(8, false), Duration::from_secs(60));
        // No overflow panic at the far end of the shift domain.
        assert_eq!(
            failed_refresh_delay(u32::MAX, false),
            Duration::from_secs(60)
        );
        // A refusal the issuer is authoritative about never gets the
        // one-second treatment, not even on its first occurrence.
        assert_eq!(failed_refresh_delay(1, true), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_transient_failures_escalate_and_a_success_resets_the_floor() {
        let source = Arc::new(RecoveringRefreshSource {
            calls: AtomicUsize::new(0),
            healthy: AtomicBool::new(false),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);

        // First failure: one second.
        assert!(refresher.token().await.is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);

        // Second failure: two seconds, so one second is not enough.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            2,
            "the second failure must not retry at the one-second floor"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        source.healthy.store(true, Ordering::SeqCst);
        assert_eq!(refresher.token().await.unwrap().as_str(), "recovered");
        assert_eq!(source.calls.load(Ordering::SeqCst), 3);

        // The success reset the count, so the next failure is back to
        // one second rather than resuming the escalation.
        source.healthy.store(false, Ordering::SeqCst);
        assert!(refresher.force_refresh().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 4);
        tokio::time::advance(Duration::from_secs(1)).await;
        source.healthy.store(true, Ordering::SeqCst);
        assert_eq!(refresher.token().await.unwrap().as_str(), "recovered");
        assert_eq!(source.calls.load(Ordering::SeqCst), 5);
    }

    /// A token endpoint answering 401 `invalid_grant` is refusing
    /// authoritatively. Calling it once a second for the life of the
    /// outage helps nobody and is how an account gets throttled or
    /// blocked at the IdP.
    #[tokio::test(start_paused = true)]
    async fn a_hard_issuer_refusal_does_not_retry_at_the_transient_cadence() {
        let source = Arc::new(TerminalRefreshSource {
            calls: AtomicUsize::new(0),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);

        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        tokio::time::advance(TERMINAL_REFRESH_RETRY_DELAY - Duration::from_millis(1)).await;
        assert!(refresher.token().await.is_err());
        assert!(refresher.force_refresh().await.is_err());
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            1,
            "a hard refusal must not be re-asked before the long interval"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    struct ProxyRefusedRefreshSource {
        calls: AtomicUsize,
    }

    impl TokenSource for ProxyRefusedRefreshSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(Error::ProxyAuthentication) })
        }
    }

    /// The token endpoint sits behind the same proxy. A CONNECT 407 there
    /// is the proxy refusing the user's proxy password: re-asking at the
    /// one-second transient floor re-sends it into a directory lockout, and
    /// reporting it as a transient refresh failure keeps the engine polling.
    /// It takes the long interval and projects to the terminal proxy
    /// verdict, with no attempt evidence for the outer request.
    #[tokio::test(start_paused = true)]
    async fn a_proxy_refused_refresh_is_paced_and_projects_to_the_proxy_verdict() {
        use bifrost_types::{AccountErrorKind, Cause, RecoveryClass, TransportErrorKind};
        let source = Arc::new(ProxyRefusedRefreshSource {
            calls: AtomicUsize::new(0),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);

        let error = refresher.token().await.expect_err("the proxy refused");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        let error = crate::token_source_account_error(
            error,
            bifrost_types::Protocol::Graph,
            bifrost_types::AccountOperation::SyncChanges,
        );
        assert_eq!(
            error.kind(),
            &AccountErrorKind::Transport(TransportErrorKind::ProxyAuthentication)
        );
        assert_eq!(error.recovery(), &RecoveryClass::ProxyCredentialsRejected);
        assert_eq!(error.telemetry_fields().status, Some(407));
        assert!(
            !error
                .chain()
                .iter()
                .any(|cause| matches!(cause, Cause::Attempt(_)))
        );

        // A token source that wraps an inner refresher's failure again must
        // not flatten the refusal back into a transient refresh failure.
        let nested = Error::RefreshFailed {
            retry_after: None,
            source: Arc::new(Error::RefreshFailed {
                retry_after: None,
                source: Arc::new(Error::ProxyAuthentication),
            }),
        };
        assert!(nested.is_proxy_authentication_refusal());
        let nested = crate::token_source_account_error(
            nested,
            bifrost_types::Protocol::Graph,
            bifrost_types::AccountOperation::SyncChanges,
        );
        assert_eq!(nested.recovery(), &RecoveryClass::ProxyCredentialsRejected);

        tokio::time::advance(TERMINAL_REFRESH_RETRY_DELAY - Duration::from_millis(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            1,
            "a rejected proxy password must not be re-sent at the transient cadence"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(refresher.token().await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn user_retry_clears_proxy_refresh_backoff() {
        assert_proxy_refresh_retried(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn user_retry_clears_proxy_refresh_deferral() {
        assert_proxy_refresh_retried(true).await;
    }

    async fn assert_proxy_refresh_retried(with_fallback: bool) {
        let source = Arc::new(ProxyRefusedRefreshSource {
            calls: AtomicUsize::new(0),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        if with_fallback {
            *refresher.lock_state() = RefreshState::Fresh {
                token: AccessToken::new("cached", Some(Instant::now() + Duration::from_secs(30))),
                refreshed_at: tokio::time::Instant::now(),
                claims: None,
                refresh_not_before: None,
            };
        }

        assert!(refresher.force_refresh().await.is_err());
        assert_eq!(refresher.token().await.is_ok(), with_fallback);
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        refresher.clear_proxy_rejection().await;
        assert!(matches!(
            refresher.snapshot(),
            Ok(TokenSnapshot::RefreshRequired)
        ));
        assert_eq!(refresher.token().await.is_ok(), with_fallback);
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    impl TokenSource for FailingRefreshSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(Error::Network {
                    message: "transient refresh failure".to_string(),
                    transmission_state: bifrost_types::TransmissionState::Unsent,
                    source: None,
                })
            })
        }
    }

    #[test]
    fn runtime_shutdown_releases_refresh_waiters_and_allows_retry() {
        use futures::FutureExt as _;

        let refresher = OAuthRefresher::new(Arc::new(StaticTokenSource::new("issuer", None)));
        let old = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        {
            let _entered = old.enter();
            assert!(refresher.token().now_or_never().is_none());
        }
        let mut first = Box::pin(refresher.force_refresh());
        let mut joined = Box::pin(refresher.token());
        {
            // Enter without running the scheduler. Shutdown drops the driver
            // before its first poll while both callers survive the runtime.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let _entered = runtime.enter();
            refresher
                .install(AccessToken::new("installed", None))
                .now_or_never()
                .unwrap();
            assert!(first.as_mut().now_or_never().is_none());
            assert!(joined.as_mut().now_or_never().is_none());
            // The superseded driver must leave the new flight alone.
            drop(old);
            assert!(first.as_mut().now_or_never().is_none());
            assert!(joined.as_mut().now_or_never().is_none());
        }
        for answer in [first.now_or_never(), joined.now_or_never()] {
            assert!(matches!(
                answer,
                Some(Err(Error::RefreshFailed { source, .. })) if matches!(*source, Error::Cancelled)
            ));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(refresher.token()).unwrap().as_str(),
            "issuer"
        );
    }

    /// A lost driver keeps an unexpired cached token, as a failed issuer call
    /// does: ordinary callers go on using it, and only a forced caller, which
    /// asked for a new one, gets the retry. Ablation: resetting to `Empty`
    /// fails the ordinary waiter and discards the token.
    #[test]
    fn a_lost_refresh_driver_keeps_the_unexpired_token() {
        use futures::FutureExt as _;

        let refresher = OAuthRefresher::new(Arc::new(StaticTokenSource::new("issuer", None)));
        *refresher.lock_state() = RefreshState::Fresh {
            token: AccessToken::new("cached", Some(Instant::now() + Duration::from_secs(30))),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut ordinary = Box::pin(refresher.token());
        let mut forced = Box::pin(refresher.force_refresh());
        {
            let _entered = runtime.enter();
            assert!(ordinary.as_mut().now_or_never().is_none());
            assert!(forced.as_mut().now_or_never().is_none());
        }
        drop(runtime);
        assert_eq!(ordinary.now_or_never().unwrap().unwrap().as_str(), "cached");
        assert!(matches!(
            forced.now_or_never(),
            Some(Err(Error::RefreshFailed { source, .. })) if matches!(*source, Error::Cancelled)
        ));
        // Served from the cache: a refresh would need a runtime.
        assert_eq!(
            refresher.token().now_or_never().unwrap().unwrap().as_str(),
            "cached"
        );
    }

    /// A waiter whose driver went away - cancelled task, panic, runtime
    /// shutdown - learns nothing about the credential. Reporting
    /// `AuthLost` turned that into
    /// `Authentication(ReauthorizationRequired)` and a terminal
    /// `RecoveryClass::AuthLost`, so a shutdown race told the engine the
    /// user had to re-authorize.
    #[tokio::test]
    async fn a_dropped_refresh_driver_is_transient_not_terminal_auth_loss() {
        let (tx, rx) = oneshot::channel::<FlightResult>();
        drop(tx);

        let Err(error) = wait_for_refresh(rx).await else {
            panic!("a driver that never answered is a failure");
        };

        match error {
            Error::RefreshFailed { source, .. } => {
                assert!(
                    matches!(*source, Error::Cancelled),
                    "the preserved source names why the driver went away"
                );
            }
            other => panic!("expected a transient RefreshFailed, got {other:?}"),
        }
    }

    /// Fails every issuer call, each only once the test releases it, so a
    /// test can park callers on the flight first.
    struct GatedFailingSource {
        calls: AtomicUsize,
        release: Arc<Notify>,
    }

    impl TokenSource for GatedFailingSource {
        fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.refresh()
        }

        fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                release.notified().await;
                Err(Error::Network {
                    message: "issuer unavailable".to_owned(),
                    transmission_state: bifrost_types::TransmissionState::Unsent,
                    source: None,
                })
            })
        }
    }

    /// A refresher whose cached token sits inside the proactive window, with
    /// a proactive flight already in progress for it.
    async fn refresher_with_failing_proactive_flight() -> (
        Arc<GatedFailingSource>,
        OAuthRefresher,
        AccessToken,
        tokio::task::JoinHandle<Result<AccessToken, Error>>,
    ) {
        let source = Arc::new(GatedFailingSource {
            calls: AtomicUsize::new(0),
            release: Arc::new(Notify::new()),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        let cached = AccessToken::new("cached", Some(Instant::now() + Duration::from_secs(30)));
        *refresher.lock_state() = RefreshState::Fresh {
            token: cached.clone(),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };
        let proactive = refresher.clone_handle();
        let proactive = tokio::spawn(async move { proactive.token().await });
        tokio::task::yield_now().await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        (source, refresher, cached, proactive)
    }

    /// A request whose 401 rejected the cached token joins a proactive
    /// flight that then fails. It must get the failure, not the token the
    /// origin just rejected (which it would spend on a second 401 and report
    /// as AuthLost), and nobody else is handed that token either.
    #[tokio::test]
    async fn a_401_joining_a_failing_proactive_flight_gets_the_failure_not_the_rejected_token() {
        let (source, refresher, cached, proactive) =
            refresher_with_failing_proactive_flight().await;
        let forced = refresher.clone_handle();
        let forced = tokio::spawn(async move { forced.force_refresh_if_unchanged(&cached).await });
        tokio::task::yield_now().await;
        source.release.notify_one();

        let forced = forced.await.expect("forced task");
        assert!(
            matches!(forced, Err(Error::RefreshFailed { .. })),
            "the 401 caller gets the issuer failure, got {forced:?}"
        );
        assert!(
            proactive.await.expect("proactive task").is_err(),
            "the rejected token is no fallback for anyone"
        );
        assert!(matches!(
            &*refresher.lock_state(),
            RefreshState::Backoff { .. }
        ));
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    /// A bare forced refresh is no evidence against the cached token: the
    /// ordinary caller keeps its remaining lifetime, but the forcing caller
    /// asked for a new token and is answered with the failure.
    #[tokio::test]
    async fn a_bare_forced_refresh_gets_the_failure_while_ordinary_callers_keep_the_fallback() {
        let (source, refresher, _cached, proactive) =
            refresher_with_failing_proactive_flight().await;
        let forced = refresher.clone_handle();
        let forced = tokio::spawn(async move { forced.force_refresh().await });
        tokio::task::yield_now().await;
        source.release.notify_one();

        assert!(forced.await.expect("forced task").is_err());
        assert_eq!(
            proactive
                .await
                .expect("proactive task")
                .expect("ordinary caller keeps the fallback")
                .as_str(),
            "cached"
        );
        assert!(matches!(
            &*refresher.lock_state(),
            RefreshState::Fresh { .. }
        ));
    }

    /// A 401 for an older token is answered with the cached replacement only
    /// while that replacement is usable. An expired one would be spent on the
    /// request's single auth retry and reported as AuthLost.
    #[tokio::test]
    async fn a_stale_401_refreshes_instead_of_returning_an_expired_replacement() {
        let source = Arc::new(RecoveringRefreshSource {
            calls: AtomicUsize::new(0),
            healthy: AtomicBool::new(true),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        *refresher.lock_state() = RefreshState::Fresh {
            token: AccessToken::new("replacement", Some(Instant::now())),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };
        let older = AccessToken::new("older", None);
        let token = refresher
            .force_refresh_if_unchanged(&older)
            .await
            .expect("refresh succeeds");
        assert_eq!(token.as_str(), "recovered");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn proactive_refresh_failure_restores_a_still_valid_token() {
        let source = Arc::new(FailingRefreshSource {
            calls: AtomicUsize::new(0),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        let token = AccessToken::new(
            "still-valid",
            Some(Instant::now() + Duration::from_secs(30)),
        );
        *refresher.lock_state() = RefreshState::Fresh {
            token,
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };

        let returned = refresher
            .token()
            .await
            .expect("transient proactive refresh failure should use cached token");

        assert_eq!(returned.as_str(), "still-valid");
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            refresher
                .token()
                .await
                .expect("retry suppression reuses the fallback token")
                .as_str(),
            "still-valid"
        );
        assert_eq!(
            source.calls.load(Ordering::SeqCst),
            1,
            "the next request must not immediately retry the failed refresh"
        );
        let state = refresher.lock_state();
        let RefreshState::Fresh { token, .. } = &*state else {
            panic!("still-valid token was not restored");
        };
        assert_eq!(token.as_str(), "still-valid");
    }

    /// The proactive-refresh window is on the tokio clock, so paused
    /// time drives it. With the refresher's instants on
    /// `std::time::Instant` this test could not exist: `advance()` moves
    /// only the tokio clock, real time barely moves inside a test, and
    /// the 60 s pre-expiry window would never open.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn paused_time_drives_the_proactive_refresh_window() {
        let source = Arc::new(RecoveringRefreshSource {
            calls: AtomicUsize::new(0),
            healthy: AtomicBool::new(true),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>);
        // Expires in 10 minutes; the window opens 60 s before that.
        let token = AccessToken::new(
            "minted",
            Some((tokio::time::Instant::now() + Duration::from_secs(600)).into_std()),
        );
        *refresher.lock_state() = RefreshState::Fresh {
            token,
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };

        assert_eq!(
            refresher.token().await.expect("cached token").as_str(),
            "minted",
            "well outside the window, the cached token is served"
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);

        // One second short of the window: still cached.
        tokio::time::advance(Duration::from_secs(539)).await;
        assert_eq!(
            refresher.token().await.expect("cached token").as_str(),
            "minted"
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);

        // Crossing into the last 60 s refreshes proactively.
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            refresher.token().await.expect("refreshed token").as_str(),
            "recovered",
            "inside the 60 s window the refresher mints a replacement"
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    /// The max-age branch (opaque tokens with no issuer TTL) is on the
    /// same clock and is likewise drivable.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn paused_time_drives_the_max_age_window_for_opaque_tokens() {
        let source = Arc::new(RecoveringRefreshSource {
            calls: AtomicUsize::new(0),
            healthy: AtomicBool::new(true),
        });
        let refresher = OAuthRefresher::new(Arc::clone(&source) as Arc<dyn TokenSource>)
            .with_max_age(Duration::from_secs(300));
        *refresher.lock_state() = RefreshState::Fresh {
            token: AccessToken::new("opaque", None),
            refreshed_at: tokio::time::Instant::now(),
            claims: None,
            refresh_not_before: None,
        };

        tokio::time::advance(Duration::from_secs(299)).await;
        assert_eq!(
            refresher.token().await.expect("cached token").as_str(),
            "opaque"
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            refresher.token().await.expect("refreshed token").as_str(),
            "recovered"
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    /// A status error built with its headers at `received`, the way the
    /// transport builds one.
    fn status_with_retry_after(value: &str, received: tokio::time::Instant) -> Error {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            HeaderValue::from_str(value).expect("valid header value"),
        );
        Error::Status {
            code: http::StatusCode::TOO_MANY_REQUESTS,
            body: Bytes::new(),
            retry_after: crate::retry_after::retry_after_hint(&headers, received),
            headers,
        }
    }

    #[test]
    fn retry_after_hint_reads_the_status_hint_anchored_at_receipt() {
        let received = tokio::time::Instant::now();
        let hint = retry_after_hint(&status_with_retry_after("30", received))
            .expect("retry-after hint should parse");
        assert_eq!(hint, RetryHint::Until(received + Duration::from_secs(30)));
    }

    #[test]
    fn retry_after_hint_preserves_an_elapsed_http_date() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234);
        let date = httpdate::fmt_http_date(at);

        assert_eq!(
            retry_after_hint(&status_with_retry_after(&date, tokio::time::Instant::now())),
            Some(RetryHint::At(at)),
            "an elapsed date is still a retry deadline, not an absent hint"
        );
    }

    /// The terminal response decides, not the history: a hinted retry
    /// followed by an unhinted final answer has no server hint left, bare
    /// or inside the attempt-history envelope the transport wraps it in.
    #[test]
    fn retry_after_hint_of_an_exhausted_budget_is_the_final_responses() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234);
        let earlier = RetryHint::At(at);
        let exhausted = || Error::RetryBudgetExhausted {
            final_response: Some(FinalResponse::received(
                http::StatusCode::SERVICE_UNAVAILABLE,
                HeaderMap::new(),
                Bytes::new(),
                tokio::time::Instant::now(),
            )),
            retry_after_history: vec![earlier],
            stop_reason: crate::RetryStopReason::AttemptBudget,
        };
        assert_eq!(retry_after_hint(&exhausted()), None);
        let wrapped = Error::AttemptHistory {
            source: Box::new(exhausted()),
            evidence: crate::RequestEvidence::new(
                vec![status_with_retry_after(
                    &httpdate::fmt_http_date(at),
                    tokio::time::Instant::now(),
                )],
                crate::CommitEvidence::Unsent,
            ),
        };
        assert_eq!(retry_after_hint(&wrapped), None);
    }

    #[test]
    fn retry_after_hint_finds_a_hint_in_prior_attempt_history() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234);
        let date = httpdate::fmt_http_date(at);

        assert_eq!(
            retry_after_hint(&Error::AttemptHistory {
                source: Box::new(Error::Timeout {
                    transmission_state: bifrost_types::TransmissionState::Unsent,
                }),
                evidence: crate::RequestEvidence::new(
                    vec![status_with_retry_after(&date, tokio::time::Instant::now())],
                    crate::CommitEvidence::Unsent,
                ),
            }),
            Some(RetryHint::At(at)),
            "a later local failure must retain the last response's retry date"
        );
    }

    #[test]
    fn token_endpoint_unauthorized_preserves_response_evidence() {
        let mut headers = HeaderMap::new();
        headers.insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Bearer error="invalid_grant""#),
        );
        let projected = arc_err_to_error(Arc::new(Error::Status {
            code: http::StatusCode::UNAUTHORIZED,
            body: Bytes::from_static(br#"{"error":"invalid_grant"}"#),
            headers,
            retry_after: None,
        }));

        let Error::AuthLost {
            transmission_state,
            final_response: Some(final_response),
            ..
        } = projected
        else {
            panic!("expected auth-lost with final response");
        };
        assert_eq!(transmission_state, None);
        assert_eq!(final_response.status, http::StatusCode::UNAUTHORIZED);
        assert!(final_response.headers.contains_key(WWW_AUTHENTICATE));
        assert_eq!(
            final_response.body,
            Bytes::from_static(br#"{"error":"invalid_grant"}"#)
        );
    }
}
