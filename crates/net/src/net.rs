//! The top-level `Net` handle and the per-account `AccountNet` view.
//!
//! Protocol crates hold an `AccountNet` and never see the underlying
//! `straumr_http::Client`. `Net` itself is process-wide; one instance is
//! shared across every account so connection pooling, rate limiting,
//! and bandwidth metering can coordinate across accounts that share a
//! host.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bifrost_types::TransmissionState;
use futures::StreamExt;
use http::header::RANGE;

use crate::auth::{CoordinatedTokenSource, DEFAULT_TOKEN_MAX_AGE, TokenSource};
use crate::bandwidth::{AccountMeter, BandwidthMeter};
use crate::budget::{BandwidthBudget, BandwidthDirection, BandwidthRegistry};
use crate::concurrency::{ConcurrencyLimit, WeakLimit};
use crate::config::NetConfig;
use crate::error::{Error, RangeFailureKind};
use crate::rate::{RateKey, RateLimit, RateLimitGovernor};
use crate::request::{
    ByteStream, Dispatch, HttpDispatch, InternalStreaming, RequestBuilder, send_streaming_inner,
};
use crate::retry::RetryPolicy;
use crate::{AccountId, ByteRange, Priority};
use crate::{DEFAULT_MAX_BUFFERED_RESPONSE, FollowRedirects};

type SharedNetResources = (
    Arc<BandwidthRegistry>,
    RateLimitGovernor,
    Arc<BandwidthMeter>,
    Arc<crate::hold::HoldRegistry>,
);

/// Process-wide HTTP transport. Holds the shared HTTP client, the
/// per-host rate-limit governor, and the bandwidth meter. Cheap to
/// clone via the inner `Arc`.
#[derive(Clone)]
pub struct Net {
    pub(crate) inner: Arc<NetInner>,
}

/// What a shared [`Net`] without usable TLS trust knows.
struct Unusable {
    detail: String,
    /// The shared constructor it came from, to ask again.
    reload: fn() -> Net,
}

/// Backing state for `Net`. Kept private so the Phase 2
/// implementation can rearrange without touching call sites.
pub(crate) struct NetInner {
    /// Caller-supplied configuration. Snapshotted at construction;
    /// runtime mutations go through the per-account handles.
    pub(crate) config: NetConfig,
    pub(crate) clients: crate::wire::Clients,
    pub(crate) tls: crate::tls::TlsConnector,
    /// Why this Net refuses every request: a shared Net whose TLS trust could
    /// not be loaded. See [`Net::shared_default`].
    unusable: Option<Unusable>,
    pub(crate) proxy: Arc<crate::proxy::Routing>,
    /// Crate-private wire dispatch seam. Production delegates to
    /// HTTP; unit tests install a scripted in-process dispatcher.
    pub(crate) dispatch: Arc<dyn Dispatch>,
    /// Accounts share a governor. Only matching host and quota scope
    /// pairs share tokens. Google and Graph include the account in the scope.
    pub(crate) governor: RateLimitGovernor,
    /// Bandwidth meter, partitioned per account.
    pub(crate) meter: Arc<BandwidthMeter>,
    bandwidth_registry: Arc<BandwidthRegistry>,
    /// Successfully registered hosts, indexed first by `AccountId`
    /// and then by the exact attachment token.
    // Registration owns host references and one meter attachment only. Holds
    // survive all account handles until expiry, concurrency claims own permits,
    // and bandwidth grants can outlive a transfer. Releasing those registries here
    // would erase provider throttles or invalidate outstanding admissions.
    // The account_hosts lock orders token changes with meter-count changes;
    // their nested lock order is always account_hosts then meter.
    pub(crate) account_hosts: Mutex<HashMap<AccountId, HashMap<u64, Vec<RateKey>>>>,
    /// Monotone identity for each `attach_account` registration.
    /// AccountNet carries this token so teardown targets the exact
    /// attachment even when the same AccountId is reopened before an
    /// older handle drops.
    pub(crate) next_registration_id: AtomicU64,
    /// Keyed concurrency scopes shared only by accounts on this Net.
    concurrency_limits: Mutex<HashMap<crate::LimitKey, WeakLimit>>,
    pub(crate) holds: Arc<crate::hold::HoldRegistry>,
}

impl Net {
    /// Open a provider hold shared by every account on this transport.
    #[must_use]
    pub fn shared_hold(&self, key: impl Into<crate::HoldKey>) -> crate::SharedHold {
        crate::SharedHold::new(Arc::clone(&self.inner.holds), key.into())
    }

    /// Lift the latch on proxy credentials a proxy refused.
    ///
    /// Once a selected proxy refuses CONNECT with 407, this Net never dials
    /// that proxy with that credential again: every request and tunnel
    /// through it fails locally with the terminal proxy refusal, so no
    /// background retry re-sends a rejected directory password. Call this on
    /// the user's retry after they have dealt with the proxy problem (a Net
    /// built with new proxy settings starts unlatched and does not need it).
    /// Requests admitted before the call cannot relatch; each route that is
    /// still refused costs one more admitted round of requests before it
    /// latches again.
    ///
    /// Clearing the latch resumes nothing by itself. Work that parked on the
    /// refusal resumes through the engine (reattach the account). When
    /// reusing an OAuth refresher, also call
    /// [`crate::OAuthRefresher::clear_proxy_rejection`] before reattaching.
    pub fn clear_proxy_rejections(&self) {
        self.inner.proxy.clear_rejections();
    }

    /// Construct a `Net` from a `NetConfig`. Builds the shared
    /// `straumr_http::Client` with the requested pool, HTTP/2 keepalive,
    /// TCP keepalive and trust-store settings. Request timeouts,
    /// User-Agent, and redirect behavior are account-scoped.
    ///
    /// # Errors
    /// Returns `Error::InvalidRequest` for invalid TLS, proxy or pool settings.
    // `Error` is a wide enum (boxed `dyn Error`, `Bytes`, `HeaderMap`)
    // and a one-shot constructor returning it trips
    // `result_large_err`. Boxing the `Err` here would force the rest
    // of the public surface to box too, which is the wrong tradeoff
    // for a process-wide constructor that runs once at startup.
    #[allow(clippy::result_large_err)]
    pub fn new(config: NetConfig) -> Result<Self, Error> {
        Self::with_bandwidth_registry(config, Arc::new(BandwidthRegistry::new()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new_with_dispatch(
        mut config: NetConfig,
        dispatch: Arc<dyn Dispatch>,
    ) -> Result<Self, Error> {
        // Scripted exchanges must never read desktop settings or fetch PAC.
        config.proxy.get_or_insert_with(Default::default);
        // Thousands of scripted accounts share the default trust settings.
        // Trust only roots supplied by the fixture, even with custom settings.
        static DEFAULT_TLS: OnceLock<crate::tls::TlsConnector> = OnceLock::new();
        let tls = if config.root_certs.is_empty()
            && !config.dangerous_accept_invalid_certs
            && config.require_extended_master_secret
        {
            if let Some(tls) = DEFAULT_TLS.get() {
                tls.clone()
            } else {
                let tls = Self::tls_with_roots(&config, false)?;
                DEFAULT_TLS.get_or_init(|| tls).clone()
            }
        } else {
            Self::tls_with_roots(&config, false)?
        };
        Self::build(config, tls, dispatch, Arc::new(BandwidthRegistry::new()))
    }

    /// Build with an injected registry shared with the engine and stream
    /// factories. Matching account ids coordinate only within one registry.
    pub fn with_bandwidth_registry(
        config: NetConfig,
        registry: Arc<BandwidthRegistry>,
    ) -> Result<Self, Error> {
        let tls = Self::build_tls(&config)?;
        Self::build(config, tls, Arc::new(HttpDispatch), registry)
    }

    /// Registry used by all accounts attached to this transport.
    #[must_use]
    pub fn bandwidth_registry(&self) -> &Arc<BandwidthRegistry> {
        &self.inner.bandwidth_registry
    }

    fn build_tls(config: &NetConfig) -> Result<crate::tls::TlsConnector, Error> {
        // Unit tests also exercise the real shared clients. Downstream builds
        // retain platform trust even when they enable test-support.
        Self::tls_with_roots(config, !cfg!(test))
    }

    fn tls_with_roots(
        config: &NetConfig,
        platform_roots: bool,
    ) -> Result<crate::tls::TlsConnector, Error> {
        let mut builder = crate::tls::TlsConnector::builder()
            .platform_roots(platform_roots)
            .danger_accept_invalid_certs(config.dangerous_accept_invalid_certs)
            .require_extended_master_secret(config.require_extended_master_secret);
        for root in &config.root_certs {
            builder = builder.add_root_certificate(root.clone());
        }
        builder.build().map_err(|e| Error::InvalidRequest {
            field: "tls",
            detail: e.to_string(),
        })
    }

    fn build(
        config: NetConfig,
        tls: crate::tls::TlsConnector,
        dispatch: Arc<dyn Dispatch>,
        bandwidth_registry: Arc<BandwidthRegistry>,
    ) -> Result<Self, Error> {
        let proxy = Arc::new(crate::proxy::Routing::new(config.proxy.as_ref())?);
        let clients = crate::wire::Clients::new(&config, tls.clone())?;
        Ok(Self {
            inner: Arc::new(NetInner {
                config,
                tls,
                unusable: None,
                clients,
                proxy,
                dispatch,
                governor: RateLimitGovernor::new(),
                meter: Arc::new(BandwidthMeter::new()),
                bandwidth_registry,
                account_hosts: Mutex::new(HashMap::new()),
                next_registration_id: AtomicU64::new(1),
                concurrency_limits: Mutex::new(HashMap::new()),
                holds: Arc::default(),
            }),
        })
    }

    // TLS trust requires separate clients, but does not partition process quota,
    // provider holds, bandwidth admission or observation.
    fn shared_build(config: NetConfig, reload: fn() -> Net) -> Self {
        static RESOURCES: OnceLock<SharedNetResources> = OnceLock::new();
        let (registry, governor, meter, holds) = RESOURCES.get_or_init(|| {
            (
                BandwidthRegistry::shared(),
                RateLimitGovernor::new(),
                Arc::new(BandwidthMeter::new()),
                Arc::default(),
            )
        });
        let tls = Self::build_tls(&config);
        let mut net = Self::usable_or_refusing(config, tls, Arc::clone(registry), reload);
        let inner = Arc::get_mut(&mut net.inner).expect("new Net is uniquely owned");
        inner.governor = governor.clone();
        inner.meter = Arc::clone(meter);
        inner.holds = Arc::clone(holds);
        net
    }

    /// A host without a CA bundle, or with an unreadable `SSL_CERT_FILE`, has
    /// no usable trust. The shared doors cannot return an error, and a mail
    /// client must not crash over the host's certificate setup: its user
    /// expects the account to report the problem. So the Net is built without
    /// any trust and refuses each request with the reason.
    fn usable_or_refusing(
        config: NetConfig,
        tls: Result<crate::tls::TlsConnector, Error>,
        registry: Arc<BandwidthRegistry>,
        reload: fn() -> Net,
    ) -> Self {
        let (tls, unusable) = match tls {
            Ok(tls) => (tls, None),
            Err(error) => (
                crate::tls::TlsConnector::builder()
                    .platform_roots(false)
                    .build()
                    .expect("a connector without roots reads nothing"),
                Some(Unusable {
                    detail: match error {
                        Error::InvalidRequest { detail, .. } => detail,
                        other => other.to_string(),
                    },
                    reload,
                }),
            ),
        };
        let mut net = Self::build(config, tls, Arc::new(HttpDispatch), registry)
            .expect("default NetConfig should build");
        Arc::get_mut(&mut net.inner)
            .expect("new Net is uniquely owned")
            .unusable = unusable;
        net
    }

    /// Fails if this Net has no usable TLS trust.
    pub(crate) fn check_usable(&self) -> Result<(), Error> {
        match &self.inner.unusable {
            None => Ok(()),
            Some(unusable) => Err(Error::InvalidRequest {
                field: "tls",
                detail: unusable.detail.clone(),
            }),
        }
    }

    // A Net that refuses is not kept, so that an account opened after the
    // host was repaired works without a restart.
    fn shared_in(slot: &OnceLock<Net>, build: impl FnOnce() -> Net) -> Self {
        if let Some(net) = slot.get() {
            return net.clone();
        }
        let net = build();
        if net.inner.unusable.is_some() {
            return net;
        }
        slot.get_or_init(|| net).clone()
    }

    /// Shared default transport for simple constructors. Applications
    /// with explicit transport ownership can still call `Net::new`
    /// and pass account handles into protocol clients directly.
    ///
    /// If the platform's trust store cannot be loaded, every request on the
    /// returned `Net` fails with [`Error::InvalidRequest`] and the reason. The
    /// next call reads the store again, and so does attaching an account to
    /// the returned `Net`. `Net::new` reports it at once.
    #[must_use]
    pub fn shared_default() -> Self {
        static DEFAULT: OnceLock<Net> = OnceLock::new();
        Self::shared_in(&DEFAULT, || {
            Net::shared_build(NetConfig::default(), Net::shared_default)
        })
    }

    /// Shared transport that accepts invalid TLS certificates.
    ///
    /// TLS trust is a property of the HTTP client, so it cannot be
    /// per-account on a shared client. Rather than silently discarding
    /// a caller's explicit request to accept invalid certificates -
    /// which would leave a self-signed deployment failing on every
    /// HTTP request while the caller believes it opted in - accounts
    /// that ask for it share a second process-wide client. Sharing is
    /// preserved within each trust class: at most two clients exist,
    /// not one per account.
    ///
    /// Prefer [`Net::shared_default`]. This exists for deployments
    /// against self-signed endpoints and is as dangerous as its name
    /// suggests.
    #[must_use]
    pub fn shared_accepting_invalid_certs() -> Self {
        static SHARED: OnceLock<Net> = OnceLock::new();
        Self::shared_in(&SHARED, || {
            let config = NetConfig {
                dangerous_accept_invalid_certs: true,
                ..NetConfig::default()
            };
            Net::shared_build(config, Net::shared_accepting_invalid_certs)
        })
    }

    /// Pick the shared transport matching a caller's TLS trust
    /// requirement. See [`Net::shared_accepting_invalid_certs`] for
    /// why this is a choice between two shared clients rather than a
    /// per-account setting.
    #[must_use]
    pub fn shared_for_tls(accept_invalid_certs: bool) -> Self {
        if accept_invalid_certs {
            Self::shared_accepting_invalid_certs()
        } else {
            Self::shared_default()
        }
    }

    /// Register an account with the transport. Returns an
    /// `AccountNet` carrying the per-account token source, rate
    /// limits, and default retry policy.
    pub fn attach_account(&self, id: AccountId, spec: AccountSpec) -> AccountNet {
        // An account factory keeps the Net that it was made with. Reopening
        // the account must do after a repair, so ask for the shared one again.
        if let Some(unusable) = &self.inner.unusable {
            let current = (unusable.reload)();
            if current.inner.unusable.is_none() {
                return current.attach_account(id, spec);
            }
        }
        let mut registered_hosts = Vec::with_capacity(spec.hosts.len());
        for limit in &spec.hosts {
            if self.inner.governor.register(limit.clone()) {
                registered_hosts.push(RateKey::new(&limit.host, &limit.quota_scope));
            }
        }
        // Default scope selection for requests that do not name one.
        // Built from the keys that actually registered, so a rejected
        // declaration cannot point requests at a bucket that does not
        // exist. Host alone cannot name a bucket once an account
        // declares two scopes on one host, and silently letting the
        // last declaration win would leave the other bucket registered,
        // refcounted, and permanently unreachable. First declaration
        // wins; reaching the others is what `RequestBuilder::quota_scope`
        // is for.
        //
        // Declaring several scopes on one host is a legitimate design (Google
        // registers one per API surface on `www.googleapis.com`), so it is not
        // announced here: an operator would see a warning on every attach of a
        // correctly configured account. The ambiguity is recorded instead, and
        // the warning fires only when a request actually reaches such a host
        // WITHOUT an explicit scope - the one case that silently debits the
        // first-declared bucket. See `resolve_quota_scope`.
        let mut rate_scopes: HashMap<String, crate::QuotaScope> = HashMap::new();
        let mut ambiguous_scope_hosts: HashSet<String> = HashSet::new();
        for key in &registered_hosts {
            match rate_scopes.get(&key.host) {
                Some(existing) if existing == &key.quota_scope => {}
                Some(_) => {
                    ambiguous_scope_hosts.insert(key.host.clone());
                }
                None => {
                    rate_scopes.insert(key.host.clone(), key.quota_scope.clone());
                }
            }
        }
        let policy = Arc::new(AccountPolicy {
            trusted_origins: spec.trusted_origins,
            token_source: spec
                .token_source
                .map(|source| CoordinatedTokenSource::with_max_age(source, spec.token_max_age)),
            rate_scopes,
            ambiguous_scope_hosts,
            default_retry: spec.default_retry,
            execution_timeout: spec.execution_timeout,
            response_headers_timeout: spec.response_headers_timeout.duration(),
            read_timeout: spec.read_timeout.map(crate::time_limit::bounded),
            max_buffered_response: spec.max_buffered_response,
            concurrency_limit: spec.concurrency_limit,
            user_agent: spec.user_agent,
            follow_redirects: spec.follow_redirects,
        });
        AccountNet {
            server_host: None,
            inner: self.register(
                id,
                Registration::New(registered_hosts),
                policy,
                Priority::Normal,
            ),
        }
    }

    /// Both fresh opens and transfers install one owner. Serialize the
    /// meter change and lookup with registration publication so a racing
    /// detach cannot substitute a later registration's counters.
    fn register(
        &self,
        id: AccountId,
        registration: Registration<'_>,
        policy: Arc<AccountPolicy>,
        priority: Priority,
    ) -> Arc<AccountNetInner> {
        let (registration_id, meter) = {
            let mut map = self
                .inner
                .account_hosts
                .lock()
                .expect("net account_hosts lock poisoned");
            let hosts = match registration {
                Registration::New(hosts) => {
                    self.inner.meter.register_account(id.clone());
                    Some(hosts)
                }
                Registration::Transfer(old) => {
                    let hosts = old
                        .registration_id
                        .and_then(|token| map.get_mut(&old.account)?.remove(&token));
                    if map.get(&old.account).is_some_and(HashMap::is_empty) {
                        map.remove(&old.account);
                    }
                    if hosts.is_some() {
                        self.inner.meter.retag_account(&old.account, id.clone());
                    }
                    hosts
                }
            };
            if let Some(hosts) = hosts {
                // Never recycle a token, even on A -> B -> A. An old A
                // handle must not be able to release the new registration.
                let token = self
                    .inner
                    .next_registration_id
                    .fetch_add(1, Ordering::Relaxed);
                map.entry(id.clone()).or_default().insert(token, hosts);
                (Some(token), self.inner.meter.account(id.clone()))
            } else {
                // A stale source has no registration to give. In particular
                // it cannot borrow a live destination's token or counters.
                (None, BandwidthMeter::inert_account(id.clone()))
            }
        };
        Arc::new(AccountNetInner {
            net: self.clone(),
            bandwidth_budget: self.inner.bandwidth_registry.budget(id.clone()),
            account: id,
            registration_id,
            first_open: OnceLock::new(),
            meter,
            policy,
            priority: Mutex::new(priority),
            server_clocks: crate::server_clock::ServerClocks::new(),
        })
    }

    /// Drop one registration for an account id.
    ///
    /// Prefer `AccountNet::detach()` when the handle is available: it
    /// targets an exact attachment token and is the only form that is
    /// correct when two live handles share an `AccountId`. This
    /// compatibility path has no handle to key on, so it removes the
    /// *oldest* registration under `id` - registration tokens are
    /// monotone, so "oldest" is well defined and this cannot become an
    /// arbitrary choice driven by `HashMap` iteration order.
    pub fn detach_account(&self, id: &AccountId) {
        self.detach_registration(id, None);
    }

    fn detach_registration(&self, id: &AccountId, registration_id: Option<u64>) {
        let hosts = {
            let mut map = self
                .inner
                .account_hosts
                .lock()
                .expect("net account_hosts lock poisoned");
            let Some(registrations) = map.get_mut(id) else {
                return;
            };
            // No token supplied means the id-only compatibility path;
            // take the oldest registration rather than whatever the
            // map happens to yield first.
            let token = registration_id.or_else(|| registrations.keys().copied().min());
            let Some(token) = token else {
                return;
            };
            let Some(hosts) = registrations.remove(&token) else {
                return;
            };
            if registrations.is_empty() {
                map.remove(id);
            }
            // Keep token removal and meter release ordered against transfers.
            self.inner.meter.forget_account(id);
            hosts
        };
        for key in hosts {
            self.inner
                .governor
                .unregister_scoped(&key.host, &key.quota_scope);
        }
    }

    /// Process-wide bandwidth meter handle. Per-account readings go
    /// through `AccountNet::meter`.
    #[must_use]
    pub fn meter(&self) -> Arc<BandwidthMeter> {
        // Export the existing owner so HTTP, the engine and socket transports
        // observe the same counters rather than separate empty meters.
        Arc::clone(&self.inner.meter)
    }

    /// Per-host rate-limit governor.
    #[must_use]
    pub fn governor(&self) -> &RateLimitGovernor {
        &self.inner.governor
    }

    /// Configuration snapshot.
    #[must_use]
    pub fn config(&self) -> &NetConfig {
        &self.inner.config
    }

    pub(crate) fn dispatch(&self) -> &Arc<dyn Dispatch> {
        &self.inner.dispatch
    }
}

/// Input to a protocol factory. A parent Net creates a registration for
/// each open. An existing attachment keeps its caller's policy and shares
/// one registration across retries and reopens of the first account.
#[derive(Clone)]
#[non_exhaustive]
pub enum AccountTransport {
    Fresh(Net),
    Attached(AccountNet),
}

impl From<Net> for AccountTransport {
    fn from(net: Net) -> Self {
        Self::Fresh(net)
    }
}

impl From<AccountNet> for AccountTransport {
    fn from(account: AccountNet) -> Self {
        Self::Attached(account)
    }
}

impl AccountTransport {
    /// Open under the engine id. Only fresh registrations evaluate
    /// `defaults`. Clones of an attachment agree on the first id even
    /// across independent factories. A different id returns `None`.
    pub fn open(
        &self,
        id: AccountId,
        defaults: impl FnOnce(&AccountId) -> AccountSpec,
    ) -> Option<AccountNet> {
        match self {
            Self::Fresh(net) => {
                let spec = defaults(&id);
                Some(net.attach_account(id, spec))
            }
            Self::Attached(account) => {
                // Cache only the registration, never a leg's tracing host.
                // Storing the original Arc in itself would leak it.
                let first = account.inner.first_open.get_or_init(|| {
                    if account.account() == &id {
                        return FirstOpen::Original;
                    }
                    let opened = account.clone().transfer_registration(id.clone());
                    // The caller may supply the opened handle to another factory.
                    let _ = opened.inner.first_open.set(FirstOpen::Original);
                    FirstOpen::Transferred(opened.inner)
                });
                let inner = match first {
                    FirstOpen::Original => &account.inner,
                    FirstOpen::Transferred(inner) => inner,
                };
                (inner.account == id).then(|| AccountNet {
                    inner: Arc::clone(inner),
                    server_host: account.server_host.clone(),
                })
            }
        }
    }
}

/// Account-scoped view onto `Net`. Carries the account identity used
/// for metering, the token source for OAuth, and the rate-limit plus
/// retry defaults the protocol crate supplied at registration.
///
/// Clones share the registration and any configured telemetry host.
#[derive(Clone)]
pub struct AccountNet {
    pub(crate) inner: Arc<AccountNetInner>,
    // Local to this protocol leg. A composed account can use the same
    // registration for two DAV servers with different base URLs.
    server_host: Option<Arc<str>>,
}

pub(crate) struct AccountNetInner {
    /// Shared underlying transport.
    pub(crate) net: Net,
    /// Account identity for metering and tracing.
    pub(crate) account: AccountId,
    /// Exact attach registration owned by this handle, absent for a stale transfer.
    pub(crate) registration_id: Option<u64>,
    first_open: OnceLock<FirstOpen>,
    /// Cached meter handle. Constructed once at registration time so
    /// the request hot path does not clone the account id or lock the
    /// meter map per attempt.
    pub(crate) meter: AccountMeter,
    policy: Arc<AccountPolicy>,
    /// Engine-controlled account priority, read by request admission. Starts
    /// at `Normal`, the engine's own default, so an account the engine has
    /// not ranked yet is neither raised nor lowered.
    pub(crate) priority: Mutex<Priority>,
    /// Shared per-id payload admission, independent of handle registration.
    pub(crate) bandwidth_budget: BandwidthBudget,
    pub(crate) server_clocks: crate::server_clock::ServerClocks,
}

enum Registration<'a> {
    New(Vec<RateKey>),
    Transfer(&'a AccountNetInner),
}

enum FirstOpen {
    Original,
    Transferred(Arc<AccountNetInner>),
}

// Every registration for this attachment shares the whole caller policy.
// Adding a knob cannot silently reset it when the engine assigns an id.
struct AccountPolicy {
    /// Provider of OAuth bearer tokens for this account.
    token_source: Option<CoordinatedTokenSource>,
    trusted_origins: Option<crate::TrustedOrigins>,
    /// Quota discriminator selected for each registered request host.
    rate_scopes: HashMap<String, crate::QuotaScope>,
    /// Hosts this account declared more than one quota scope for. A request
    /// to one of them without an explicit `RequestBuilder::quota_scope` is
    /// the only ambiguous case, and is the one that warns.
    ambiguous_scope_hosts: HashSet<String>,
    /// Default retry policy applied to every request unless the
    /// caller overrides via `RequestBuilder::retry`.
    default_retry: RetryPolicy,
    /// Default total request timeout. Individual builders may override it.
    execution_timeout: Option<Duration>,
    /// Deadline for dispatch to produce response headers.
    response_headers_timeout: Option<Duration>,
    /// Inactivity deadline between response body chunks.
    read_timeout: Option<Duration>,
    /// Buffered response ceiling for this account.
    max_buffered_response: Option<usize>,
    /// Weight-1 claim composed with every request concurrency claim.
    concurrency_limit: Option<ConcurrencyLimit>,
    /// User-Agent header inserted unless the request supplied one.
    user_agent: String,
    /// Account-scoped redirect policy and trusted-host allowlist.
    follow_redirects: FollowRedirects,
}

/// Release the registration when the last clone of the handle goes.
///
/// Google calls `detach()` explicitly; the JMAP HTTP
/// transport attaches and never does, so `NetInner::account_hosts` and
/// the meter map grew by one entry per JMAP account open for the
/// process lifetime. Making the release automatic closes the leak for
/// every caller instead of relying on each one to remember, and leaves
/// the explicit `detach()` as the way to release early.
///
/// The teardown is keyed on this handle's exact `registration_id`,
/// which is what makes the reference doc's "a stale Drop cannot detach
/// the replacement" true rather than aspirational. `detach_registration`
/// returns before touching the meter or the governor when that token is
/// no longer present, so a Drop after an explicit `detach()`, or after
/// a transfer retired the token to another id, is a complete no-op.
impl Drop for AccountNetInner {
    fn drop(&mut self) {
        if let Some(token) = self.registration_id {
            self.net.detach_registration(&self.account, Some(token));
        }
    }
}

/// A provider-minted URL whose bytes are themselves a session credential.
///
/// Construction declares sensitivity only. The provider must admit the URL
/// before sending it; this type does not validate its origin or scheme.
#[derive(Clone)]
pub struct SessionUrl(String);

/// Restricted builder for provider-admitted credential URLs.
///
/// Account bearer injection is disabled, redirects are disabled, and transport
/// URL diagnostics are redacted. Conversion into [`RequestBuilder`] preserves
/// these settings. Its hop-policy and redirect-policy setters then record a
/// deferred [`Error::InvalidRequest`] rather than changing the locked policy.
#[must_use = "request builders do nothing unless sent"]
pub struct SessionRequestBuilder(RequestBuilder);

impl SessionRequestBuilder {
    /// Append a header, retaining any invalid-header error until send.
    /// Caller-provided Authorization headers are still sent unchanged.
    pub fn header(self, name: &str, value: &str) -> Self {
        Self(self.0.header(name, value))
    }

    /// Set the request body to raw bytes.
    pub fn body(self, body: bytes::Bytes) -> Self {
        Self(self.0.body(body))
    }

    /// Override the account's retry policy for this request.
    pub fn retry(self, retry: crate::RetryPolicy) -> Self {
        Self(self.0.retry(retry))
    }

    /// Override the total deadline, including admission, retries and body drain.
    pub fn timeout(self, timeout: std::time::Duration) -> Self {
        Self(self.0.timeout(timeout))
    }

    /// Share one absolute deadline across protocol legs.
    pub fn deadline(self, deadline: crate::RequestDeadline) -> Self {
        Self(self.0.deadline(deadline))
    }

    /// Let the provider interpret selected statuses with their full bodies.
    pub fn statuses_as_data(self, statuses: impl IntoIterator<Item = http::StatusCode>) -> Self {
        Self(self.0.statuses_as_data(statuses))
    }

    /// Declare whether the transport may replay this wire request.
    pub fn replay(self, replay: crate::ReplayPolicy) -> Self {
        Self(self.0.replay(replay))
    }

    /// Send with the locked session policy and return the buffered response.
    /// Deferred configuration errors are returned before dispatch; transport
    /// URL diagnostics are redacted on every error path.
    #[must_use = "request futures do nothing unless awaited or polled"]
    pub async fn send(self) -> Result<crate::Response, crate::Error> {
        self.0.send().await
    }
}

impl From<SessionRequestBuilder> for RequestBuilder {
    fn from(builder: SessionRequestBuilder) -> Self {
        builder.0
    }
}

impl SessionUrl {
    /// Mark a provider session URL as a credential after provider admission.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }
}

impl std::fmt::Debug for SessionUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionUrl([redacted])")
    }
}

impl std::fmt::Display for SessionUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted session URL]")
    }
}

impl AccountNet {
    /// Read the same coordinating bearer cache used by HTTP requests.
    /// Non-HTTP wire paths must use this lifecycle, including its backoff.
    pub async fn bearer(&self) -> Result<Option<crate::AccessToken>, Error> {
        match &self.inner.policy.token_source {
            Some(source) => source.current().await.map(Some),
            None => Ok(None),
        }
    }

    /// Open a provider hold in the parent transport's registry.
    #[must_use]
    pub fn shared_hold(&self, key: impl Into<crate::HoldKey>) -> crate::SharedHold {
        self.net().shared_hold(key)
    }

    pub(crate) fn trusted_origins(&self) -> Option<&crate::TrustedOrigins> {
        self.inner.policy.trusted_origins.as_ref()
    }

    pub(crate) fn rate_scope_for(&self, host: &str) -> &crate::QuotaScope {
        self.inner
            .policy
            .rate_scopes
            .get(host)
            .unwrap_or(&crate::QuotaScope::HostOnly)
    }

    /// Allow request tracing to name the host of a configured HTTP server
    /// without registering a rate limit or granting credential trust.
    /// Supply only the account's configured base URL. A provider template
    /// can expand an account or object id into a host label.
    #[must_use]
    pub fn with_server_url_for_tracing(mut self, base_url: &str) -> Self {
        self.server_host = url::Url::parse(base_url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .and_then(|url| url.host_str().map(Arc::from));
        self
    }

    /// Record only configured literals matching the first hop.
    pub(crate) fn declared_host<'a>(&'a self, host: &str) -> Option<&'a str> {
        self.inner
            .policy
            .rate_scopes
            .get_key_value(host)
            .map(|(declared, _)| declared.as_str())
            .or_else(|| self.server_host.as_deref().filter(|&name| name == host))
    }

    /// Whether this account declared several quota scopes on `host`, so a
    /// request without an explicit scope falls to the first-declared one.
    pub(crate) fn has_ambiguous_rate_scope(&self, host: &str) -> bool {
        self.inner.policy.ambiguous_scope_hosts.contains(host)
    }

    /// True when two account handles use the same process-wide client,
    /// governor, and meter.
    #[must_use]
    pub fn shares_transport_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner.net.inner, &other.inner.net.inner)
    }

    /// Start a `GET` request. Not async because the builder itself is
    /// pure construction; the network round-trip happens in
    /// `RequestBuilder::send`.
    #[must_use]
    pub fn get(&self, url: &str) -> RequestBuilder {
        RequestBuilder::new(self.clone(), http::Method::GET, url)
    }

    /// Start a request with any standard or extension HTTP method.
    /// Accept either URL text or an already parsed URL, canonicalized at entry.
    #[must_use]
    pub fn request(&self, method: http::Method, url: impl AsRef<str>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), method, url)
    }

    /// Start a request using net-minted destination proof. Account-level
    /// restrictions are still checked before automatic bearer lookup, so proof
    /// from another policy cannot bypass this account's configured restriction.
    #[must_use]
    pub fn admitted_request(
        &self,
        method: http::Method,
        url: &crate::AdmittedUrl,
    ) -> RequestBuilder {
        self.request(method, url.as_url().clone())
    }

    /// Send to a provider-admitted, pre-authenticated session URL.
    ///
    /// Suppresses the account bearer, redacts transport URL diagnostics and
    /// disables redirects together. Users expect an upload credential and its
    /// payload to stay on the provider-admitted destination.
    ///
    /// Only payload, deadline, replay and accounting controls are exposed.
    pub fn session_request(&self, method: http::Method, url: &SessionUrl) -> SessionRequestBuilder {
        SessionRequestBuilder(
            self.request(method, &url.0)
                .without_bearer_auth()
                .credential_url()
                .follow_redirects(crate::FollowRedirects::Disabled)
                .lock_session(),
        )
    }

    /// Start a `POST` request.
    #[must_use]
    pub fn post(&self, url: &str) -> RequestBuilder {
        RequestBuilder::new(self.clone(), http::Method::POST, url)
    }

    /// Start a `PUT` request.
    #[must_use]
    pub fn put(&self, url: &str) -> RequestBuilder {
        RequestBuilder::new(self.clone(), http::Method::PUT, url)
    }

    /// Start a `PATCH` request.
    #[must_use]
    pub fn patch(&self, url: &str) -> RequestBuilder {
        RequestBuilder::new(self.clone(), http::Method::PATCH, url)
    }

    /// Start a `DELETE` request.
    #[must_use]
    pub fn delete(&self, url: &str) -> RequestBuilder {
        RequestBuilder::new(self.clone(), http::Method::DELETE, url)
    }

    /// Stream a download. Issues a GET with optional `Range` header,
    /// applies retry + rate-limit + bandwidth metering, and wraps the
    /// response body in a `ByteStream` that increments the meter on
    /// every chunk.
    ///
    /// When a `Range` was requested, the response must be `206 Partial
    /// Content` with a `Content-Range` that matches the requested
    /// window. A `200 OK` to a ranged request means the server
    /// collapsed the range and would return the full resource; that
    /// would silently corrupt any caller that asked for a specific
    /// byte window, so we reject it with `Error::RangeNotHonored`
    /// before yielding any chunk. When no `Range` was requested we
    /// accept `200 OK` as before.
    ///
    /// A `range` with `length = Some(0)` is degenerate: the caller
    /// asked for zero bytes. Rather than emit `bytes=N-N` (one byte)
    /// or `bytes=N-(N-1)` (RFC-invalid), we short-circuit before
    /// touching the network and return an empty `ByteStream`. The
    /// bandwidth meter and rate-limit governor are not touched for a
    /// zero-byte read.
    pub async fn download_stream(
        &self,
        url: &str,
        range: Option<ByteRange>,
    ) -> Result<ByteStream, Error> {
        self.download_stream_gated(url, range, crate::DownloadGate::default())
            .await
    }

    /// `download_stream` under a shared hold: the GET honours `gate`'s hold
    /// key (see `RequestBuilder::hold_gate` / `absorb_short_holds`) and runs
    /// its header-time error observer (`observe_error_status`). The range
    /// contract, the zero-length short circuit and the absence of any
    /// concurrency claim are unchanged; the gate takes no permit.
    pub async fn download_stream_gated(
        &self,
        url: &str,
        range: Option<ByteRange>,
        gate: crate::DownloadGate,
    ) -> Result<ByteStream, Error> {
        // Short-circuit zero-length: no network round-trip, empty
        // stream. Avoids the degenerate `bytes=N-N` encoding (one
        // byte) and the RFC-9110-invalid `bytes=N-(N-1)` form.
        if matches!(
            range,
            Some(ByteRange {
                length: Some(0),
                ..
            })
        ) {
            let empty = futures::stream::empty::<Result<bytes::Bytes, Error>>();
            return Ok(Box::pin(empty));
        }
        // Build the request: GET with optional Range header, going
        // through the full retry/rate-limit/traceparent stack.
        let want_range = match range {
            Some(r) => Some(encode_range(r)?),
            None => None,
        };
        let mut builder = self.get(url);
        if let Some(ref r) = want_range {
            builder = builder.header(RANGE.as_str(), r);
        }
        let crate::DownloadGate {
            hold_key,
            absorb_short_holds,
            on_error_status,
        } = gate;
        if let Some(key) = hold_key {
            builder = builder.hold_gate(key);
            if absorb_short_holds {
                builder = builder.absorb_short_holds();
            }
        }
        if let Some(observer) = on_error_status {
            builder = builder.observe_error_status(move |response| observer(response));
        }

        let InternalStreaming {
            evidence,
            status,
            headers,
            retry_after: _,
            body,
            account: _,
            deadline,
            bytes_out: _,
            bytes_in,
            permit,
            span,
            trace_id,
        } = send_streaming_inner(builder, false).await?;

        // Ranged-download safety: if the caller asked for a specific
        // window we must see a `206 Partial Content` with a matching
        // `Content-Range`. Anything else means the server gave us
        // bytes that do not match the requested offset; assembling
        // them into the caller's blob would corrupt it silently.
        let validated = (|| {
            if let (Some(want), Some(requested)) = (want_range.as_deref(), range) {
                if status != http::StatusCode::PARTIAL_CONTENT {
                    return Err(Error::RangeNotHonored {
                        kind: RangeFailureKind::ResponseNotPartial,
                        message: format!(
                            "expected 206 Partial Content for Range request {want}, got {status}"
                        ),
                    });
                }
                let Some(got_hv) = headers.get(http::header::CONTENT_RANGE) else {
                    return Err(Error::RangeNotHonored {
                        kind: RangeFailureKind::MissingContentRange,
                        message: format!(
                            "206 response for Range request {want} omitted Content-Range header"
                        ),
                    });
                };
                let got = got_hv.to_str().unwrap_or("");
                if !content_range_matches(requested, got) {
                    return Err(Error::RangeNotHonored {
                        kind: RangeFailureKind::ContentRangeMismatch,
                        message: format!("content-range mismatch: requested {want}, got {got}"),
                    });
                }
            }

            Ok(())
        })();
        if let Err(error) = validated {
            return Err(evidence.finish(error));
        }
        // Wrap the body in a metering + bandwidth-cap adapter.
        let metered = wrap_metered(body, self.clone(), deadline, bytes_in);
        // A range refused above is a pre-handoff rejection and the zero-length
        // short-circuit has no HTTP body: neither is a streamed body.
        Ok(crate::telemetry::observe_streamed_body(
            &span,
            &http::Method::GET,
            trace_id.as_deref(),
            crate::request::hold_permit(evidence.wrap_stream(metered), permit),
        ))
    }

    /// Per-account meter handle.
    #[must_use]
    pub fn meter(&self) -> AccountMeter {
        self.inner.meter.clone()
    }

    /// Set the shared account payload smoothing cap. Finite rates are positive.
    /// See `BandwidthBudget` for the allowance bound and plaintext scope.
    pub fn set_bandwidth_cap(&self, bps: Option<bifrost_types::BandwidthCap>) {
        self.inner
            .bandwidth_budget
            .set_cap(bps.map(bifrost_types::BandwidthCap::get));
    }

    /// Current shared cap; None means unlimited.
    #[must_use]
    pub fn bandwidth_cap(&self) -> Option<u64> {
        self.inner.bandwidth_budget.cap()
    }

    /// Shared account admission budget, also usable by stream adapters.
    #[must_use]
    pub fn bandwidth_budget(&self) -> &BandwidthBudget {
        &self.inner.bandwidth_budget
    }

    /// Set the engine-controlled account priority. A request's place in the
    /// concurrency and rate queues is its `WorkClass` applied to this value,
    /// read once when the request enters admission: live work runs at it,
    /// backfill below it, Interactive requests at `Foreground` regardless.
    pub fn set_priority(&self, p: Priority) {
        *self
            .inner
            .priority
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = p;
    }

    /// Current account priority.
    #[must_use]
    pub fn priority(&self) -> Priority {
        *self
            .inner
            .priority
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Clock readings of the servers that answered this account, retained
    /// ones first: `Account::server_clocks` for an account that owns this
    /// handle. Clones share the readings, and so does every open over one
    /// supplied `AccountNet`. The stream does not keep the handle alive and
    /// ends with its last clone.
    pub fn server_clocks(&self) -> bifrost_types::AccountStream<bifrost_types::ServerClockReading> {
        self.inner.server_clocks.subscribe()
    }

    /// The account this handle is scoped to.
    #[must_use]
    pub fn account(&self) -> &AccountId {
        &self.inner.account
    }

    /// Detach this exact account registration. Idempotent across
    /// cloned handles.
    pub fn detach(&self) {
        if let Some(token) = self.inner.registration_id {
            self.inner
                .net
                .detach_registration(&self.inner.account, Some(token));
        }
    }

    /// Default retry policy applied to requests on this account.
    #[must_use]
    pub fn default_retry(&self) -> &RetryPolicy {
        &self.inner.policy.default_retry
    }

    pub(crate) fn execution_timeout(&self) -> Option<Duration> {
        self.inner.policy.execution_timeout
    }

    pub(crate) fn response_headers_timeout(&self) -> Option<Duration> {
        self.inner.policy.response_headers_timeout
    }

    pub(crate) fn read_timeout(&self) -> Option<Duration> {
        self.inner.policy.read_timeout
    }

    pub(crate) fn max_buffered_response(&self) -> Option<usize> {
        self.inner.policy.max_buffered_response
    }

    /// Return the live limit for `key` on this account's owning Net.
    /// Existing limits keep their capacity even if `limit` differs; resize
    /// explicitly with `ConcurrencyLimit::set_limit`. Entries are weak, so a
    /// key gets a fresh limit after all its handles and claims are dropped.
    #[must_use]
    pub fn shared_concurrency_limit(
        &self,
        key: impl Into<crate::LimitKey>,
        limit: usize,
    ) -> ConcurrencyLimit {
        let key = key.into();
        let mut registry = self
            .inner
            .net
            .inner
            .concurrency_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = registry.get(&key).and_then(WeakLimit::upgrade) {
            let current = existing.limit();
            if current != limit {
                tracing::warn!(key = %key, existing_limit = current, requested_limit = limit,
                    "shared concurrency limit already exists; use set_limit to resize");
            }
            return existing;
        }
        registry.retain(|_, entry| entry.upgrade().is_some());
        let handle = ConcurrencyLimit::new(limit);
        registry.insert(key, handle.downgrade());
        handle
    }

    pub(crate) fn concurrency_limit(&self) -> Option<&ConcurrencyLimit> {
        self.inner.policy.concurrency_limit.as_ref()
    }

    pub(crate) fn user_agent(&self) -> &str {
        &self.inner.policy.user_agent
    }

    pub(crate) fn follow_redirects(&self) -> &FollowRedirects {
        &self.inner.policy.follow_redirects
    }

    /// Underlying token source. Exposed so the OAuth refresher in
    /// `auth.rs` can share the trait object across requests.
    #[must_use]
    pub fn token_source(&self) -> Option<&Arc<dyn TokenSource>> {
        self.inner
            .policy
            .token_source
            .as_ref()
            .map(CoordinatedTokenSource::as_source)
    }

    /// Begin tracing for an exchange using this account's Net. Protocol
    /// upgrades that supply their own wire dispatch share this lifecycle.
    #[must_use]
    pub fn begin_trace(
        &self,
        url: &url::Url,
        method: &http::Method,
        headers: &mut http::header::HeaderMap,
    ) -> crate::trace::TraceExchange {
        crate::trace::TraceExchange::begin(
            url,
            headers,
            method,
            self.inner.net.inner.config.trace_recorder.as_deref(),
        )
    }

    /// Underlying shared `Net` handle. Crate-internal: used by the
    /// request pipeline to reach the governor and the HTTP client.
    pub(crate) fn net(&self) -> &Net {
        &self.inner.net
    }

    /// Hand this registration to another id outside a factory. The new
    /// owner inherits the policy and current priority. Old clones keep
    /// their in-flight grants but cannot detach the new owner. A detached
    /// source gives an inert meter. The same id keeps the original owner.
    ///
    /// For repeatable factory opens use [`AccountTransport::open`].
    #[must_use]
    pub fn transfer_registration(self, id: AccountId) -> Self {
        if self.account() == &id {
            return self;
        }
        Self {
            inner: self.net().register(
                id,
                Registration::Transfer(&self.inner),
                Arc::clone(&self.inner.policy),
                self.priority(),
            ),
            server_host: self.server_host,
        }
    }
}

/// Caller-supplied spec describing how `Net::attach_account` should
/// register an account: which hosts have rate limits, where bearer
/// tokens come from, and what retry budget to apply by default.
#[non_exhaustive]
pub struct AccountSpec {
    /// Rate buckets to register. An empty list registers none. Without
    /// an explicit scope, requests to undeclared hosts still look up
    /// `QuotaScope::HostOnly` in the shared governor.
    pub hosts: Vec<RateLimit>,
    /// Raw input boundary: attachment admits this into a CoordinatedTokenSource.
    /// Optional OAuth token provider. Coordinating sources are retained as-is;
    /// raw providers are wrapped in an `OAuthRefresher` using `token_max_age`.
    /// A retained source owns its proactive refresh and backoff policy.
    /// `None` expresses an account that does not use bearer auth.
    pub token_source: Option<Arc<dyn TokenSource>>,
    /// Exact destinations for automatic bearers and caller Authorization headers.
    /// `None` leaves admission to the protocol leg; JMAP, whose destinations
    /// come from session templates no origin set can describe, relies on it.
    /// A configured empty set refuses every such credential destination.
    /// HopPolicy credentials have their own per-leg admission authority.
    pub trusted_origins: Option<crate::TrustedOrigins>,
    /// Default retry policy.
    pub default_retry: RetryPolicy,
    /// Execution budget for buffered requests (`send`). The clock starts
    /// with the call and pauses for each concurrency claim wait. It covers
    /// rate admission, token work, attempts, retry waits, redirects and
    /// body drain. Streamed responses never take it. A caller's `timeout`
    /// or `deadline` also bounds claim waits and the earlier expiry wins.
    /// `without_execution_budget` exempts a request, `without_timeout`
    /// clears both bounds and `None` sets no account budget.
    pub execution_timeout: Option<Duration>,
    /// Per-attempt response-header bound.
    /// Connection setup itself is controlled by `NetConfig::connect_timeout`.
    pub response_headers_timeout: ResponseHeadersTimeout,
    /// Inactivity deadline between response body chunks.
    pub read_timeout: Option<Duration>,
    /// Ceiling for buffered response bodies. `None` disables it.
    pub max_buffered_response: Option<usize>,
    /// Bound on this account's simultaneously in-flight requests. `None`
    /// leaves them unbounded. Pass the same handle to several accounts to
    /// bound them together. Request claims add to this weight-1 claim,
    /// including when they name the same limit.
    pub concurrency_limit: Option<ConcurrencyLimit>,
    /// User-Agent header used for requests from this account.
    pub user_agent: String,
    /// Method-aware redirect policy, including the account's trusted hosts.
    /// A single request can override it with
    /// `RequestBuilder::follow_redirects`.
    pub follow_redirects: FollowRedirects,
    /// Refresh max-age for opaque bearer tokens without an expiry hint.
    pub token_max_age: Duration,
}

/// Per-attempt time allowed for response headers after dispatch.
/// A single choice avoids precedence between two names for the same clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResponseHeadersTimeout {
    /// Do not impose a per-attempt response-header deadline.
    Unbounded,
    /// Bound the wait for response headers by this duration.
    Bounded(Duration),
}

impl ResponseHeadersTimeout {
    fn duration(self) -> Option<Duration> {
        match self {
            Self::Unbounded => None,
            Self::Bounded(duration) => Some(duration),
        }
    }
}

impl AccountSpec {
    /// Common account defaults used by protocol clients.
    #[must_use]
    pub fn new(token_source: Option<Arc<dyn TokenSource>>) -> Self {
        Self {
            hosts: Vec::new(),
            trusted_origins: None,
            token_source,
            default_retry: RetryPolicy::default(),
            execution_timeout: None,
            response_headers_timeout: ResponseHeadersTimeout::Bounded(Duration::from_secs(10)),
            read_timeout: Some(Duration::from_secs(30)),
            max_buffered_response: Some(DEFAULT_MAX_BUFFERED_RESPONSE),
            concurrency_limit: None,
            user_agent: format!("bifrost-net/{}", env!("CARGO_PKG_VERSION")),
            follow_redirects: FollowRedirects::default(),
            token_max_age: DEFAULT_TOKEN_MAX_AGE,
        }
    }
}

/// Encode a `ByteRange` as an HTTP `Range` header value.
///
/// `length = None` means "from start to the end of the resource",
/// which is the RFC 9110 `bytes=N-` open-ended form. `length = Some(n)`
/// means `bytes=start-(start+n-1)` inclusive.
///
/// A `length = Some(0)` request returns an empty stream upstream in
/// `AccountNet::download_stream`; the encoder treats `Some(0)` as a
/// local invalid range and returns `Error::RangeNotHonored` with
/// `RangeFailureKind::LocalInvalid`.
///
/// `start + length` is checked for `u64` overflow. Previously the
/// saturating math would silently emit `bytes=start-u64::MAX`, which
/// servers either reject or fulfil with the full tail of the resource
/// (silent semantics drift). We surface
/// `Error::RangeNotHonored { kind: LocalInvalid, .. }` instead so
/// callers see the configuration bug immediately.
// `Error` is intentionally wide (Bytes + HeaderMap), so a Result-wrapping
// constructor trips `result_large_err`. The alternative (boxing) would
// force a `Box<Error>` through every caller's error chain; ranges are an
// uncommon path and the wide Err is a workspace-consistent tradeoff.
#[allow(clippy::result_large_err)]
pub(crate) fn encode_range(range: ByteRange) -> Result<String, Error> {
    match range.length {
        None => Ok(format!("bytes={}-", range.start)),
        Some(0) => Err(Error::RangeNotHonored {
            kind: RangeFailureKind::LocalInvalid,
            message: "zero-length range".to_owned(),
        }),
        Some(n) => {
            let Some(end_plus_one) = range.start.checked_add(n) else {
                return Err(Error::RangeNotHonored {
                    kind: RangeFailureKind::LocalInvalid,
                    message: format!(
                        "range overflow: start {} + length {n} exceeds u64::MAX",
                        range.start,
                    ),
                });
            };
            // `end_plus_one >= 1` because `n > 0` here.
            let end = end_plus_one - 1;
            Ok(format!("bytes={}-{}", range.start, end))
        }
    }
}

/// Compare a `Range` request header against the corresponding
/// `Content-Range` response header. Server format is
/// `bytes <first>-<last>/<total>` or `bytes <first>-<last>/*`.
/// Returns `true` if:
///
/// - Closed request (`bytes=N-M`): the response's first matches
///   exactly. The last either matches exactly or, when the
///   resource is shorter than the requested window, equals the
///   known resource tail.
/// - Open-ended request (`bytes=N-`): the response's first matches
///   the request's first AND, when the total is known
///   (`/<total>`), the response's last equals `total - 1` (i.e.
///   covers bytes N through the end of the resource). When the
///   server returns `/*` (total unknown) we accept any last >= N
///   because we cannot verify the tail.
///
/// The previous open-ended check accepted any response end >= start,
/// which permitted truncated bodies (e.g. server returns `bytes
/// 0-9/100` to `bytes=0-` and the caller assembled a 10-byte slice
/// believing it had the full resource).
fn content_range_matches(req_range: ByteRange, resp_range: &str) -> bool {
    let req_start_n = req_range.start;
    let req_end_n = match req_range.length {
        Some(0) => return false,
        Some(length) => match req_start_n.checked_add(length - 1) {
            Some(end) => Some(end),
            None => return false,
        },
        None => None,
    };

    // Parse `bytes START-END/TOTAL` from the response side.
    let Some(resp_rest) = resp_range.strip_prefix("bytes ") else {
        return false;
    };
    let Some((range_part, total_part)) = resp_rest.split_once('/') else {
        return false;
    };
    let Some((resp_start, resp_end)) = range_part.split_once('-') else {
        return false;
    };
    let Ok(resp_start_n) = resp_start.trim().parse::<u64>() else {
        return false;
    };
    let Ok(resp_end_n) = resp_end.trim().parse::<u64>() else {
        return false;
    };

    if resp_start_n != req_start_n || resp_end_n < resp_start_n {
        return false;
    }
    let total_trim = total_part.trim();
    let total_known: Option<u64> = if total_trim == "*" {
        None
    } else {
        match total_trim.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return false,
        }
    };
    if let Some(total) = total_known
        && resp_end_n >= total
    {
        return false;
    }
    match req_end_n {
        Some(end) => {
            resp_end_n == end
                || total_known
                    .is_some_and(|total| total > 0 && resp_end_n == total - 1 && resp_end_n < end)
        }
        // Open-ended request: must cover the full tail of the
        // resource when the total is known. With total unknown
        // (`*`), we cannot verify and accept any end >= start.
        None => match total_known {
            Some(total) => total > 0 && resp_end_n == total - 1,
            None => resp_end_n >= req_start_n,
        },
    }
}

/// Deliver bounded payload slices through the shared inbound budget.
pub(crate) fn wrap_metered(
    body: ByteStream,
    account: AccountNet,
    deadline: crate::RequestDeadline,
    request_bytes: crate::request::RequestByteCounter,
) -> ByteStream {
    wrap_delivery(body, account, deadline, request_bytes, None)
}

/// Diagnostic drains limit delivery before admission. Bytes buffered in the
/// current driver chunk but abandoned after the limit remain unpaid.
pub(crate) fn wrap_delivery(
    body: ByteStream,
    account: AccountNet,
    deadline: crate::RequestDeadline,
    request_bytes: crate::request::RequestByteCounter,
    limit: Option<usize>,
) -> ByteStream {
    let stream = futures::stream::unfold(
        (
            body,
            bytes::Bytes::new(),
            limit.unwrap_or(usize::MAX),
            false,
        ),
        move |(mut body, mut chunk, mut remaining, done)| {
            let account = account.clone();
            let request_bytes = request_bytes.clone();
            async move {
                if done || remaining == 0 {
                    return None;
                }
                let result = async {
                    deadline.check_body()?;
                    while chunk.is_empty() {
                        let Some(next) = deadline.bound_body(body.next()).await? else {
                            return Ok(None);
                        };
                        chunk = next?;
                        let n = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                        account.meter().record_bytes_in(n);
                        request_bytes.record(n);
                        deadline.check_body()?;
                    }
                    let grant = loop {
                        let mut grant = deadline
                            .bound_body(
                                account
                                    .bandwidth_budget()
                                    .ready(BandwidthDirection::Inbound, chunk.len().min(remaining)),
                            )
                            .await?;
                        deadline.check_body()?;
                        if grant.offer() {
                            break grant;
                        }
                    };
                    let len = grant.granted();
                    let slice = chunk.split_to(len);
                    grant.finish(len);
                    remaining -= len;
                    Ok(Some(slice))
                }
                .await;
                match result {
                    Ok(Some(slice)) => Some((Ok(slice), (body, chunk, remaining, false))),
                    Ok(None) => None,
                    Err(error) => Some((Err(error), (body, chunk, remaining, true))),
                }
            }
        },
    );
    Box::pin(stream)
}

/// Time only the wait for the next chunk. Local bandwidth waits happen outside.
pub(crate) fn into_byte_stream(
    response: crate::wire::Response,
    read_timeout: Option<Duration>,
) -> ByteStream {
    let stream = response.into_body();
    let Some(read_timeout) = read_timeout else {
        return stream;
    };
    use futures::StreamExt;
    let timed = futures::stream::unfold((stream, false), move |(mut stream, done)| async move {
        if done {
            return None;
        }
        match tokio::time::timeout(read_timeout, stream.next()).await {
            Ok(Some(item)) => Some((item, (stream, false))),
            Ok(None) => None,
            Err(_) => Some((
                Err(Error::Timeout {
                    transmission_state: TransmissionState::Acknowledged,
                }),
                (stream, true),
            )),
        }
    });
    Box::pin(timed)
}

#[cfg(test)]
mod tests {
    use super::content_range_matches;
    use super::{
        AccountId, AccountSpec, AccountTransport, ByteRange, FollowRedirects, Net, encode_range,
    };
    use crate::StaticTokenSource;
    use crate::config::NetConfig;
    use crate::rate::{RateKey, RateLimit};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn content_range_rejects_inverted_response_range() {
        assert!(!content_range_matches(
            ByteRange {
                start: 100,
                length: None
            },
            "bytes 100-99/100"
        ));
    }

    // ---- AccountSpec defaults -----------------------------------------
    //
    // These three defaults used to live on `NetConfig` and were pinned
    // by tests there. The process-wide/per-account split moved the
    // fields onto `AccountSpec` and the old tests went with the fields
    // they described, which left the defaults themselves unpinned.
    // They are re-pinned here, on their new home.

    #[tokio::test]
    async fn a_shared_net_without_trust_refuses_with_the_reason_and_is_not_kept() {
        use crate::{BandwidthRegistry, Error};
        use std::sync::OnceLock;
        fn config() -> NetConfig {
            NetConfig {
                proxy: Some(Default::default()),
                ..NetConfig::default()
            }
        }
        fn without_trust(reload: fn() -> Net) -> Net {
            Net::usable_or_refusing(
                config(),
                Err(Error::InvalidRequest {
                    field: "tls",
                    detail: "no usable platform root certificate".into(),
                }),
                Arc::new(BandwidthRegistry::new()),
                reload,
            )
        }
        fn failed() -> Net {
            without_trust(failed)
        }
        fn good() -> Net {
            Net::new(config()).unwrap()
        }
        let slot = OnceLock::new();
        let net = Net::shared_in(&slot, failed);
        let account = net.attach_account(AccountId("no-trust".into()), AccountSpec::new(None));
        let error = account
            .get("https://mail.test/")
            .without_bearer_auth()
            .send()
            .await
            .err()
            .expect("nothing can be trusted");
        assert!(
            matches!(
                error.terminal(),
                Error::InvalidRequest { field: "tls", detail }
                    if detail == "no usable platform root certificate"
            ),
            "{error:?}"
        );
        let Err(error) = account.connect_tunnel("wss://mail.test/").await else {
            panic!("a tunnel opened without trust");
        };
        assert!(matches!(
            error.get_ref().and_then(|e| e.downcast_ref::<Error>()),
            Some(Error::InvalidRequest { field: "tls", .. })
        ));

        // The host was repaired. A factory still holds the Net that refused.
        let reopened = without_trust(good)
            .attach_account(AccountId("reopened".into()), AccountSpec::new(None));
        assert!(reopened.net().check_usable().is_ok());
        let repaired = Net::shared_in(&slot, good);
        assert!(repaired.check_usable().is_ok());
        assert!(Arc::ptr_eq(
            &repaired.inner,
            &Net::shared_in(&slot, failed).inner
        ));
    }

    #[test]
    fn tls_trust_selects_between_two_shared_clients() {
        // TLS trust is a client property, so it cannot be per-account
        // on a shared client. The split must not resolve that by
        // silently discarding the caller's choice: an account that
        // asked to accept invalid certificates gets a different shared
        // client, not the default one.
        let secure = Net::shared_for_tls(false);
        let also_secure = Net::shared_for_tls(false);
        let insecure = Net::shared_for_tls(true);
        let also_insecure = Net::shared_for_tls(true);

        assert!(
            Arc::ptr_eq(&secure.inner, &also_secure.inner),
            "accounts with the same trust requirement share one client"
        );
        assert!(
            Arc::ptr_eq(&insecure.inner, &also_insecure.inner),
            "sharing is preserved WITHIN the insecure class too - the \
             point of the split is one client per trust class, not one \
             per account"
        );
        assert!(
            !Arc::ptr_eq(&secure.inner, &insecure.inner),
            "a caller that opted into invalid certificates must not be \
             handed the strict client, which would fail every request \
             while appearing to have opted in"
        );
    }

    #[test]
    fn default_redirect_policy_is_enabled_with_ten_hops() {
        let spec = AccountSpec::new(None);
        let FollowRedirects::Enabled(policy) = spec.follow_redirects else {
            panic!("redirect following is on by default");
        };
        assert_eq!(
            policy.max_hops, 10,
            "ten hops is the transport default, and callers \
             rely on the default rather than setting it"
        );
        assert!(
            matches!(policy.cross_origin, crate::CrossOrigin::Any),
            "the default admits cross-origin redirects; protocols can restrict it"
        );
    }

    #[test]
    fn token_max_age_leaves_a_margin_under_a_typical_one_hour_ttl() {
        let spec = AccountSpec::new(None);
        assert!(
            spec.token_max_age < Duration::from_secs(60 * 60),
            "an opaque token with no expiry hint must be refreshed before \
             a typical one-hour TTL lapses, not exactly at it"
        );
    }

    #[test]
    fn a_bare_account_spec_carries_a_read_timeout() {
        let spec = AccountSpec::new(None);
        assert!(
            spec.read_timeout.is_some(),
            "the client-level read timeout moved per-account in the \
             NetConfig split; if the default is None, a server that \
             stalls mid-body blocks a caller with no total deadline \
             forever"
        );
    }

    #[tokio::test]
    async fn a_huge_read_timeout_is_limited_on_attach() {
        let net = Net::new(NetConfig::default()).unwrap();
        for (timeout, kept) in [
            (Some(Duration::MAX), Some(crate::time_limit::LONGEST)),
            (Some(Duration::from_secs(5)), Some(Duration::from_secs(5))),
            (None, None),
        ] {
            let mut spec = AccountSpec::new(None);
            spec.read_timeout = timeout;
            let account = net.attach_account(AccountId("read-timeout".into()), spec);
            assert_eq!(account.read_timeout(), kept);
        }
    }

    #[test]
    fn content_range_rejects_end_at_or_after_total() {
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-99/99"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: None
            },
            "bytes 0-100/100"
        ));
    }

    #[test]
    fn content_range_accepts_valid_open_ended_tail() {
        assert!(content_range_matches(
            ByteRange {
                start: 10,
                length: None
            },
            "bytes 10-99/100"
        ));
    }

    // ---- encode_range -------------------------------------------------

    #[test]
    fn encode_range_emits_inclusive_closed_ranges() {
        let encoded = encode_range(ByteRange {
            start: 0,
            length: Some(100),
        })
        .expect("closed range encodes");
        assert_eq!(
            encoded, "bytes=0-99",
            "HTTP ranges are inclusive, so a 100-byte read ends at 99"
        );

        let encoded = encode_range(ByteRange {
            start: 500,
            length: Some(1),
        })
        .expect("single-byte range encodes");
        assert_eq!(encoded, "bytes=500-500");
    }

    #[test]
    fn encode_range_emits_the_open_ended_form_for_no_length() {
        let encoded = encode_range(ByteRange {
            start: 42,
            length: None,
        })
        .expect("open-ended range encodes");
        assert_eq!(encoded, "bytes=42-");
    }

    /// `Some(0)` is degenerate: `bytes=N-N` would be one byte and
    /// `bytes=N-(N-1)` is RFC-invalid. `download_stream` short-circuits
    /// it before the encoder is reached; the encoder rejects it so a
    /// hand-rolled call site still sees the error path.
    #[test]
    fn encode_range_rejects_a_zero_length_window() {
        let err = encode_range(ByteRange {
            start: 7,
            length: Some(0),
        })
        .expect_err("zero-length range is a local input error");
        assert!(matches!(
            err,
            crate::error::Error::RangeNotHonored {
                kind: crate::error::RangeFailureKind::LocalInvalid,
                ..
            }
        ));
    }

    /// `start + length` overflow used to saturate into
    /// `bytes=N-u64::MAX`, which servers either reject or answer with
    /// the whole tail. Surfacing the local error keeps the caller's bug
    /// visible.
    #[test]
    fn encode_range_rejects_start_plus_length_overflow() {
        let err = encode_range(ByteRange {
            start: u64::MAX - 1,
            length: Some(10),
        })
        .expect_err("overflowing range is a local input error");
        match err {
            crate::error::Error::RangeNotHonored { kind, message } => {
                assert_eq!(kind, crate::error::RangeFailureKind::LocalInvalid);
                assert!(message.contains("overflow"), "got {message}");
            }
            other => panic!("expected RangeNotHonored, got {other:?}"),
        }
    }

    #[test]
    fn encode_range_accepts_the_largest_representable_window() {
        let encoded = encode_range(ByteRange {
            start: 0,
            length: Some(u64::MAX),
        })
        .expect("start 0 plus u64::MAX does not overflow");
        assert_eq!(encoded, format!("bytes=0-{}", u64::MAX - 1));
    }

    // ---- content_range_matches ---------------------------------------

    #[test]
    fn content_range_matches_an_exact_closed_window() {
        assert!(content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-99/1000"
        ));
        assert!(content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-99/*"
        ));
    }

    #[test]
    fn content_range_accepts_a_legally_shortened_closed_window() {
        assert!(content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-49/50"
        ));
    }

    #[test]
    fn content_range_rejects_a_short_window_before_the_resource_tail() {
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-49/1000"
        ));
    }

    #[test]
    fn content_range_rejects_a_shifted_start() {
        assert!(!content_range_matches(
            ByteRange {
                start: 10,
                length: Some(10)
            },
            "bytes 11-19/100"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 10,
                length: None
            },
            "bytes 11-99/100"
        ));
    }

    #[test]
    fn content_range_rejects_malformed_syntax_on_either_side() {
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes=0-99/100"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-99"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0/100"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-xyz/100"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            "bytes 0-99/xyz"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: Some(100)
            },
            ""
        ));
    }

    /// An open-ended request against an unknown total cannot be
    /// verified, so any end at or past the start is accepted.
    #[test]
    fn content_range_open_ended_with_unknown_total_accepts_any_tail() {
        assert!(content_range_matches(
            ByteRange {
                start: 10,
                length: None
            },
            "bytes 10-10/*"
        ));
        assert!(content_range_matches(
            ByteRange {
                start: 10,
                length: None
            },
            "bytes 10-999999/*"
        ));
        assert!(!content_range_matches(
            ByteRange {
                start: 10,
                length: None
            },
            "bytes 10-9/*"
        ));
    }

    #[test]
    fn content_range_rejects_a_zero_total_resource() {
        assert!(!content_range_matches(
            ByteRange {
                start: 0,
                length: None
            },
            "bytes 0-0/0"
        ));
    }

    fn build_net() -> Net {
        Net::new(NetConfig::default()).expect("default NetConfig should build")
    }

    fn build_spec(host: &str) -> AccountSpec {
        let token_source = Arc::new(StaticTokenSource::new("test-token", None));
        AccountSpec {
            hosts: vec![RateLimit {
                host: host.to_string(),
                quota_scope: crate::QuotaScope::HostOnly,
                quota_per_second: 1.0,
                cost_default: 1,
                burst: 1,
            }],
            ..AccountSpec::new(Some(token_source))
        }
    }

    fn account_hosts_snapshot(net: &Net, id: &AccountId) -> Option<Vec<RateKey>> {
        let map = net
            .inner
            .account_hosts
            .lock()
            .expect("net account_hosts lock poisoned");
        map.get(id)
            .and_then(|registrations| registrations.values().next().cloned())
    }

    /// The leak: the JMAP HTTP transport attaches and never calls
    /// `detach()`, so `account_hosts` and the meter map grew by one
    /// entry per account open for the process lifetime. Release is now
    /// automatic on the last clone.
    #[test]
    fn dropping_the_last_handle_releases_the_registration() {
        let net = build_net();
        let id = AccountId("dropped".to_string());
        let account = net.attach_account(id.clone(), build_spec("drop.example"));
        let clone = account.clone();
        assert!(account_hosts_snapshot(&net, &id).is_some());

        drop(account);
        assert!(
            account_hosts_snapshot(&net, &id).is_some(),
            "a surviving clone still owns the registration"
        );

        drop(clone);
        assert!(
            account_hosts_snapshot(&net, &id).is_none(),
            "the last clone going away must release the registration"
        );
    }

    /// Drop is keyed on the exact attachment token, which is what makes
    /// "a stale Drop cannot detach the replacement" true rather than
    /// aspirational. Two live handles under one `AccountId` must not
    /// interfere.
    #[test]
    fn a_dropped_handle_does_not_detach_a_sibling_under_the_same_id() {
        let net = build_net();
        let id = AccountId("duplicate".to_string());
        let first = net.attach_account(id.clone(), build_spec("dup.example"));
        let second = net.attach_account(id.clone(), build_spec("dup.example"));

        drop(first);
        assert!(
            account_hosts_snapshot(&net, &id).is_some(),
            "the second attachment's registration must survive"
        );

        drop(second);
        assert!(account_hosts_snapshot(&net, &id).is_none());
    }

    /// An explicit `detach()` followed by the handle going out of scope
    /// must not double-release: `detach_registration` returns before
    /// touching the meter or the governor once the token is gone.
    #[test]
    fn an_explicit_detach_then_drop_is_not_a_double_release() {
        let net = build_net();
        let id = AccountId("explicit".to_string());
        let survivor = net.attach_account(id.clone(), build_spec("shared.example"));
        let early = net.attach_account(id.clone(), build_spec("shared.example"));

        early.detach();
        drop(early);

        assert!(
            account_hosts_snapshot(&net, &id).is_some(),
            "the double release would have taken the survivor's registration too"
        );
        drop(survivor);
        assert!(account_hosts_snapshot(&net, &id).is_none());
    }

    #[test]
    fn factory_transfer_shares_policy_and_registration_but_keeps_each_tracing_host() {
        let net = build_net();
        let seed_id = AccountId("seed".into());
        let id = AccountId("opened".into());
        let seed = net.attach_account(seed_id.clone(), build_spec("quota.example"));
        let open = |host: &str| {
            let leg = seed.clone().with_server_url_for_tracing(host);
            AccountTransport::from(leg)
                .open(id.clone(), |_| panic!("already attached"))
                .unwrap()
        };
        let a = open("https://a.example");
        let b = open("https://b.example");
        assert!(Arc::ptr_eq(&a.inner, &b.inner));
        assert!(Arc::ptr_eq(&seed.inner.policy, &a.inner.policy));
        assert_eq!(a.declared_host("a.example"), Some("a.example"));
        assert_eq!(b.declared_host("b.example"), Some("b.example"));
        assert_eq!(b.declared_host("a.example"), None);
        assert!(
            AccountTransport::from(b)
                .open(seed_id.clone(), |_| unreachable!())
                .is_none()
        );
        assert!(account_hosts_snapshot(&net, &seed_id).is_none());
        a.meter().record_bytes_in(17);
        drop(a);
        assert_eq!(net.meter().account(id.clone()).bytes_in(), 17);
        drop(seed);
        assert_eq!(net.meter().account(id.clone()).bytes_in(), 0);
        assert!(account_hosts_snapshot(&net, &id).is_none());
    }

    #[test]
    fn transfer_back_to_original_id_cannot_revive_stale_teardown_authority() {
        let net = build_net();
        let id = AccountId("original".into());
        let old = net.attach_account(id.clone(), build_spec("quota.example"));
        let other = old.clone().transfer_registration(AccountId("other".into()));
        let current = other.transfer_registration(id.clone());
        old.detach();
        drop(old);
        current.meter().record_bytes_in(13);
        assert_eq!(net.meter().account(id.clone()).bytes_in(), 13);
        drop(current);
        assert_eq!(net.meter().account(id).bytes_in(), 0);
    }

    /// A cross-id transfer retires the token, so the old handle's Drop finds
    /// nothing under the old id and must leave the renamed registration
    /// alone.
    #[test]
    fn dropping_a_transferred_handles_predecessor_does_not_release_the_new_id() {
        let net = build_net();
        let old = AccountId("before".to_string());
        let new = AccountId("after".to_string());
        let original = net.attach_account(old.clone(), build_spec("transferdrop.example"));
        let renamed = original.clone().transfer_registration(new.clone());

        drop(original);
        assert!(
            account_hosts_snapshot(&net, &new).is_some(),
            "the moved registration belongs to the renamed handle"
        );

        drop(renamed);
        assert!(account_hosts_snapshot(&net, &new).is_none());
    }

    /// Same-id transfer returns the same handle rather than a second inner
    /// sharing one `registration_id`. Two inners on one token is
    /// ambiguous ownership - whichever dropped first would release a
    /// registration the other still depends on.
    #[test]
    fn a_same_id_transfer_does_not_mint_a_second_owner_of_one_token() {
        let net = build_net();
        let id = AccountId("stable".to_string());
        let original = net.attach_account(id.clone(), build_spec("same.example"));
        let rebuilt = original.clone().transfer_registration(id.clone());
        assert_eq!(rebuilt.account(), &id);

        drop(original);
        assert!(
            account_hosts_snapshot(&net, &id).is_some(),
            "the rebuilt handle must still own a live registration"
        );

        drop(rebuilt);
        assert!(account_hosts_snapshot(&net, &id).is_none());
    }

    #[test]
    fn transfer_moves_host_registrations_and_registers_meter() {
        let net = build_net();
        let old = AccountId("old".to_string());
        let new = AccountId("new".to_string());
        let original = net.attach_account(old.clone(), build_spec("transfer.example"));
        assert_eq!(original.account(), &old);
        let hosts_before = account_hosts_snapshot(&net, &old).expect("old id has hosts");
        assert_eq!(hosts_before, vec![RateKey::new("transfer.example", "")]);

        let transferred = original.clone().transfer_registration(new.clone());

        assert_eq!(transferred.account(), &new);
        assert!(
            account_hosts_snapshot(&net, &old).is_none(),
            "old id should no longer hold host registrations after transfer",
        );
        let hosts_after = account_hosts_snapshot(&net, &new).expect("new id has hosts");
        assert_eq!(
            hosts_after, hosts_before,
            "transfer moves the same host list under the new id",
        );
        transferred.meter().record_bytes_in(5);
        assert_eq!(net.meter().account(new).bytes_in(), 5);
    }

    #[test]
    fn transfer_with_same_id_is_idempotent() {
        let net = build_net();
        let id = AccountId("stable".to_string());
        let original = net.attach_account(id.clone(), build_spec("transfer.example"));
        let _transferred = original.clone().transfer_registration(id.clone());
        let hosts = account_hosts_snapshot(&net, &id).expect("id still has hosts");
        assert_eq!(
            hosts,
            vec![RateKey::new("transfer.example", "")],
            "transfer with same id must not drop the host registration",
        );
    }

    /// The id-only compatibility path has no token to key on. It must
    /// still be deterministic: registration tokens are monotone, so it
    /// takes the oldest attachment rather than whatever `HashMap`
    /// iteration order yields.
    #[test]
    fn id_only_detach_removes_the_oldest_registration() {
        let net = build_net();
        let id = AccountId("compat".to_string());
        let _first = net.attach_account(id.clone(), build_spec("first.example"));
        let _second = net.attach_account(id.clone(), build_spec("second.example"));

        net.detach_account(&id);

        assert_eq!(
            net.governor()
                .cost_default_for_scoped("first.example", crate::QuotaScope::HostOnly),
            None,
            "the oldest attachment is the one that went away"
        );
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("second.example", crate::QuotaScope::HostOnly),
            Some(1)
        );

        net.detach_account(&id);
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("second.example", crate::QuotaScope::HostOnly),
            None
        );
        net.detach_account(&id);
    }

    /// A transfer on a handle whose registration has already been torn
    /// down has nothing to move. The replacement handle must be inert
    /// rather than silently adopting another attachment's counters.
    #[test]
    fn transfer_of_a_detached_registration_yields_an_inert_meter() {
        let net = build_net();
        let id = AccountId("gone".to_string());
        let account = net.attach_account(id.clone(), build_spec("gone.example"));
        account.meter().record_bytes_in(7);
        account.detach();

        let transferred = account.transfer_registration(AccountId("renamed".to_string()));

        transferred.meter().record_bytes_in(11);
        assert_eq!(
            transferred.meter().bytes_in(),
            0,
            "a transfer with no live registration must not record or report bytes"
        );
        assert!(
            account_hosts_snapshot(&net, &AccountId("renamed".to_string())).is_none(),
            "a dead registration must not resurrect host bookkeeping under the new id"
        );
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("gone.example", crate::QuotaScope::HostOnly),
            None
        );
    }

    #[test]
    fn duplicate_account_ids_detach_by_exact_registration() {
        let net = build_net();
        let id = AccountId("reopened".to_string());
        let first = net.attach_account(id.clone(), build_spec("old.example"));
        first.meter().record_bytes_in(10);
        let second = net.attach_account(id.clone(), build_spec("new.example"));
        assert_eq!(second.meter().bytes_in(), 10);

        first.detach();

        assert_eq!(
            net.governor()
                .cost_default_for_scoped("old.example", crate::QuotaScope::HostOnly),
            None
        );
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("new.example", crate::QuotaScope::HostOnly),
            Some(1)
        );
        assert_eq!(
            net.meter().account(id.clone()).bytes_in(),
            10,
            "the live attachment keeps the shared meter registered"
        );
        first.detach();
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("new.example", crate::QuotaScope::HostOnly),
            Some(1),
            "repeated stale teardown is idempotent"
        );

        second.meter().record_bytes_in(5);
        second.detach();
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("new.example", crate::QuotaScope::HostOnly),
            None
        );
        assert_eq!(net.meter().account(id).bytes_in(), 0);
        assert_eq!(
            second.meter().bytes_in(),
            15,
            "the detached cached handle retains its frozen snapshot"
        );
    }

    #[test]
    fn rejected_registration_cannot_unregister_a_later_valid_account() {
        let net = build_net();
        let id = AccountId("invalid-first".to_string());
        let token_source = Arc::new(StaticTokenSource::new("test-token", None));
        let invalid = net.attach_account(
            id.clone(),
            AccountSpec {
                hosts: vec![RateLimit {
                    host: "shared.example".to_string(),
                    quota_scope: crate::QuotaScope::HostOnly,
                    quota_per_second: f64::NAN,
                    cost_default: 1,
                    burst: 1,
                }],
                ..AccountSpec::new(Some(token_source))
            },
        );
        let valid = net.attach_account(id, build_spec("shared.example"));

        invalid.detach();
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("shared.example", crate::QuotaScope::HostOnly),
            Some(1)
        );
        valid.detach();
        assert_eq!(
            net.governor()
                .cost_default_for_scoped("shared.example", crate::QuotaScope::HostOnly),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transfer_uses_destination_budget_and_keeps_source_grants_attributed() {
        let net = build_net();
        let source = net.attach_account(AccountId("source-budget".into()), AccountSpec::new(None));
        let destination = net.attach_account(
            AccountId("destination-budget".into()),
            AccountSpec::new(None),
        );
        source.set_bandwidth_cap(bifrost_types::BandwidthCap::new(10));
        destination.set_bandwidth_cap(bifrost_types::BandwidthCap::new(1));
        let mut outstanding = source
            .bandwidth_budget()
            .reserve(crate::BandwidthDirection::Inbound, 10);
        assert!(outstanding.offer());
        let transferred = source
            .clone()
            .transfer_registration(destination.account().clone());
        assert_eq!(transferred.bandwidth_cap(), Some(1));
        transferred.set_bandwidth_cap(bifrost_types::BandwidthCap::new(2));
        assert_eq!(destination.bandwidth_cap(), Some(2));
        assert_eq!(source.bandwidth_cap(), Some(10));
        outstanding.finish(10);
        let now = tokio::time::Instant::now();
        assert_eq!(
            source
                .bandwidth_budget()
                .reserve(crate::BandwidthDirection::Inbound, 10)
                .ready_at(),
            now + Duration::from_secs(1)
        );
        assert_eq!(
            transferred
                .bandwidth_budget()
                .reserve(crate::BandwidthDirection::Inbound, 2)
                .ready_at(),
            now
        );
    }

    #[test]
    fn injected_registry_coordinates_distinct_nets_and_default_registries_are_private() {
        let registry = Arc::new(crate::BandwidthRegistry::new());
        let first = Net::with_bandwidth_registry(NetConfig::default(), Arc::clone(&registry))
            .expect("first Net");
        let second = Net::with_bandwidth_registry(NetConfig::default(), Arc::clone(&registry))
            .expect("second Net");
        assert!(Arc::ptr_eq(first.bandwidth_registry(), &registry));
        let id = AccountId("shared-budget".into());
        let a = first.attach_account(id.clone(), AccountSpec::new(None));
        let b = second.attach_account(id.clone(), AccountSpec::new(None));
        a.set_bandwidth_cap(bifrost_types::BandwidthCap::new(7));
        assert_eq!(b.bandwidth_cap(), Some(7));
        let private = build_net().attach_account(id, AccountSpec::new(None));
        assert_eq!(private.bandwidth_cap(), None);
    }
}

#[cfg(test)]
mod coordinating_resource_tests {
    use super::*;
    use crate::{AccessToken, OAuthRefresher, StaticTokenSource};

    #[tokio::test]
    async fn coordinating_sources_survive_multiple_attachments() {
        let source: Arc<dyn TokenSource> = Arc::new(OAuthRefresher::new(Arc::new(
            StaticTokenSource::new("shared", None),
        )));
        let net = Net::new(NetConfig::default()).unwrap();
        let mut spec = AccountSpec::new(Some(Arc::clone(&source)));
        spec.token_max_age = Duration::ZERO;
        let first = net.attach_account(AccountId("coordinated-first".into()), spec);
        let mut spec = AccountSpec::new(Some(Arc::clone(&source)));
        spec.token_max_age = Duration::ZERO;
        let second = net.attach_account(AccountId("coordinated-second".into()), spec);
        assert!(Arc::ptr_eq(
            first.inner.policy.token_source.as_ref().unwrap(),
            &source
        ));
        assert!(Arc::ptr_eq(
            second.inner.policy.token_source.as_ref().unwrap(),
            &source
        ));
        assert_eq!(first.bearer().await.unwrap().unwrap().as_str(), "shared");
        assert_eq!(second.bearer().await.unwrap().unwrap().as_str(), "shared");
    }

    #[tokio::test]
    async fn bearer_reads_the_http_refresh_cache_for_plain_sources() {
        struct Source;
        impl TokenSource for Source {
            fn current(&self) -> bifrost_types::AccountFuture<Result<AccessToken, Error>> {
                Box::pin(async { Ok(AccessToken::new("stale", None)) })
            }
            fn refresh(&self) -> bifrost_types::AccountFuture<Result<AccessToken, Error>> {
                Box::pin(async { Ok(AccessToken::new("fresh", None)) })
            }
        }
        let net = Net::new(NetConfig::default()).unwrap();
        let account = net.attach_account(
            AccountId("plain-bearer".into()),
            AccountSpec::new(Some(Arc::new(Source))),
        );
        account
            .inner
            .policy
            .token_source
            .as_ref()
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!(account.bearer().await.unwrap().unwrap().as_str(), "fresh");
    }

    #[test]
    fn shared_tls_clients_share_process_resources() {
        let trusted = Net::shared_default();
        let permissive = Net::shared_accepting_invalid_certs();
        assert!(!Arc::ptr_eq(&trusted.inner, &permissive.inner));
        assert!(Arc::ptr_eq(
            trusted.bandwidth_registry(),
            permissive.bandwidth_registry()
        ));
        assert!(Arc::ptr_eq(&trusted.inner.holds, &permissive.inner.holds));
        assert!(Arc::ptr_eq(&trusted.inner.meter, &permissive.inner.meter));
        let id = AccountId("shared-tls-resource-test".into());
        let first = trusted.attach_account(id.clone(), AccountSpec::new(None));
        let second = permissive.attach_account(id, AccountSpec::new(None));
        first.set_bandwidth_cap(bifrost_types::BandwidthCap::new(17));
        assert_eq!(second.bandwidth_cap(), Some(17));
    }
}
