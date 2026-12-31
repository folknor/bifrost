//! Construction-time proxy routing shared by HTTP and protocol upgrades.

use std::io;
use std::pin::Pin;
#[cfg(test)]
use std::sync::Arc;

use straumr_proxy::{Handshake, Proxy, Resolver, Scheme, Step, Target};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Explicit proxy routing. Empty fields select direct connections.
/// Values use the same syntax as HTTP_PROXY, HTTPS_PROXY and NO_PROXY.
///
/// ```
/// let mut proxy = bifrost_net::proxy::ProxyConfig::new();
/// proxy.https = "http://proxy.example:8080".into();
/// proxy.no_proxy = "localhost,internal.example".into();
/// let mut config = bifrost_net::NetConfig::new();
/// config.proxy = Some(proxy);
/// ```
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ProxyConfig {
    /// Proxy for HTTP and ws destinations.
    pub http: String,
    /// Proxy for HTTPS and wss destinations.
    pub https: String,
    /// Bypass list, including host suffixes, addresses and CIDR ranges.
    pub no_proxy: String,
}

impl ProxyConfig {
    /// Construct direct routing with all proxy fields empty.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// A TLS or CONNECT refusal reported by a selected HTTP(S) proxy.
///
/// This is stored as the source of the `io::Error` returned by
/// [`crate::AccountNet::connect_tunnel`]. Callers can recover it with
/// `error.get_ref().and_then(|source| source.downcast_ref::<TunnelError>())`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TunnelError {
    /// TLS to the selected HTTPS proxy failed while building the connector
    /// from Net's TLS policy, in the handshake, or during CONNECT. The proxy's
    /// refusal of a client certificate can arrive as late as that.
    #[error("TLS to proxy failed: {source}")]
    ProxyTls {
        /// Original TLS error.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
    /// The proxy requires or rejected authentication for CONNECT.
    #[error("proxy authentication required for CONNECT (HTTP 407)")]
    ProxyAuthenticationRequired,
    /// The proxy refused CONNECT with a status other than 2xx.
    #[error("proxy refused CONNECT with HTTP {status}")]
    ProxyRefused {
        /// CONNECT response status.
        status: u16,
    },
}

impl TunnelError {
    /// The account-error primary cause and structured status this refusal
    /// classifies as. Kept here, beside the enum, so the match is exhaustive:
    /// `TunnelError` is `#[non_exhaustive]`, so a consumer in another crate
    /// could only match it with a wildcard, and a variant added later would
    /// silently fall into that consumer's generic transient-network arm. A
    /// variant added here fails to compile until it is classified.
    ///
    /// - `ProxyAuthenticationRequired` is the terminal
    ///   `Transport(ProxyAuthentication)` (recovery `ProxyCredentialsRejected`),
    ///   status 407. Never `AuthLost`: the proxy, not the mail origin, refused
    ///   the credentials, and a retry re-sends the rejected proxy password.
    /// - `ProxyTls` is `Transport(Tls)`.
    /// - `ProxyRefused` keeps the CONNECT status in the server-error lane, so
    ///   central recovery tells a permanent refusal from a transient 5xx. It
    ///   is never fed through the origin status table, where a proxy 401 or
    ///   403 would read as a mail reauthorization or permission error.
    ///
    /// `diagnostic` is caller-authored support text; foreign error text from
    /// the proxy path can echo credentials and is not included.
    #[must_use]
    pub fn primary_cause(
        &self,
        diagnostic: bifrost_types::DiagnosticText,
    ) -> (bifrost_types::PrimaryCause, Option<u16>) {
        use bifrost_types::{PrimaryCause, ServerCause, TransportCause, TransportErrorKind};
        match self {
            Self::ProxyAuthenticationRequired => (
                PrimaryCause::Transport(TransportCause::new(
                    TransportErrorKind::ProxyAuthentication,
                    Some(diagnostic),
                )),
                Some(407),
            ),
            Self::ProxyTls { .. } => (
                PrimaryCause::Transport(TransportCause::new(
                    TransportErrorKind::Tls,
                    Some(diagnostic),
                )),
                None,
            ),
            Self::ProxyRefused { status } => (
                PrimaryCause::Server(ServerCause::error(Some(*status))),
                Some(*status),
            ),
        }
    }
}

/// The handshake with an HTTPS proxy failed. A connection that broke is a
/// failure of TLS here, as on the ordinary HTTP path, but one that timed out
/// is a timeout wherever it happens.
fn proxy_tls_error(error: crate::tls::TlsError) -> io::Error {
    if error.is_timeout() {
        return io::Error::new(io::ErrorKind::TimedOut, error);
    }
    io::Error::other(TunnelError::ProxyTls {
        source: Box::new(error),
    })
}

/// CONNECT failed over an established TLS session with the proxy. Only an
/// error of that session is one of TLS. An end that TLS did not announce is
/// the end of the connection, as over cleartext. Refusals pass through: both
/// tests look at the error itself and never at its causes.
fn proxy_stream_error(error: io::Error) -> io::Error {
    use crate::tls::{TlsError, is_timeout};
    if error.kind() == io::ErrorKind::UnexpectedEof {
        return error;
    }
    if let Some(tls) = TlsError::of(&error) {
        return proxy_tls_error(tls);
    }
    if is_timeout(&error) && error.kind() != io::ErrorKind::TimedOut {
        return io::Error::new(io::ErrorKind::TimedOut, error);
    }
    error
}

/// The routing snapshot plus the latch on proxy credentials the proxy
/// refused.
///
/// The latch: once a selected proxy refuses CONNECT with 407 for the
/// credential this Net sends it, no later request or tunnel through that
/// proxy with that credential is dialed again; each fails locally with the
/// same terminal proxy refusal. An enterprise user whose proxy rejects their
/// directory password expects the proxy-settings problem surfaced, not a
/// background loop (orphan teardown retries, push registration reruns,
/// account reopen, OAuth refresh, several coordinators on one Net) sending
/// the rejected password into a lockout. Routes that bypass the proxy, and
/// other proxies or credentials, are unaffected.
///
/// It lives exactly as long as the routing snapshot: proxy settings cannot
/// change under a Net, so a Net built with new settings starts unlatched, and
/// [`crate::Net::clear_proxy_rejections`] is the user-act door for a retry
/// with the same settings. Only a credentialed route latches (no password,
/// no lockout to protect, and per-destination 407 policies exist), and only a
/// CONNECT refusal sets it. A chain can relay a downstream proxy's 407 for
/// one destination even when the first hop accepts this Net's credential.
/// Latching on [`crate::Error::ProxyAuthenticationResponse`] would then block
/// healthy destinations that share that credential.
pub(crate) struct Routing {
    resolver: Resolver,
    system: bool,
    rejections: std::sync::Mutex<Rejections>,
}

/// Refused proxy credentials, and the epoch that orders admissions against
/// [`Routing::clear_rejections`]: a refusal latches only when the attempt was
/// admitted in the current epoch, so a request admitted before a clear cannot
/// relatch a route the user just reset.
#[derive(Default)]
struct Rejections {
    epoch: u64,
    rejected: Vec<RouteKey>,
}

// Proxy equality includes the credential and never renders it.
pub(crate) type RouteKey = Proxy;

/// How a request URL leaves this Net.
pub(crate) struct Route {
    pub(crate) proxy: Proxy,
    /// The latch key, when the route carries this Net's proxy credential.
    pub(crate) key: Option<RouteKey>,
    /// A plain-http destination sent in absolute form to an HTTP(S) forward
    /// proxy, whose own refusal arrives as an ordinary 407 response.
    pub(crate) forward: bool,
}

/// Admission into a latched route: the epoch a refusal must match to latch.
#[derive(Clone)]
pub(crate) struct Admission {
    key: RouteKey,
    epoch: u64,
}

impl Admission {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Routing {
    pub(crate) fn new(config: Option<&ProxyConfig>) -> Result<Self, crate::Error> {
        let resolver = match config {
            Some(c) => Resolver::explicit(&straumr_proxy::ProxyConfig {
                http: c.http.as_str().into(),
                https: c.https.as_str().into(),
                no_proxy: c.no_proxy.clone(),
                ..Default::default()
            })
            .map_err(|e| crate::Error::InvalidRequest {
                field: "proxy",
                detail: e.to_string(),
            })?,
            // Keep the first successful reading for the life of the Net.
            None => Resolver::builder()
                .refresh(std::time::Duration::MAX)
                .build(),
        };
        Ok(Self {
            resolver,
            system: config.is_none(),
            rejections: Default::default(),
        })
    }

    async fn select(&self, target: Target) -> io::Result<Option<Proxy>> {
        let resolver = self.resolver.clone();
        let lookup = move || resolver.lookup(&target);
        // System discovery can run programs or evaluate a PAC script.
        let routes = if self.system {
            tokio::task::spawn_blocking(lookup)
                .await
                .map_err(io::Error::other)?
        } else {
            lookup()
        }
        .map_err(io::Error::other)?;
        // Pin the preferred route through dispatch. Trying another proxy
        // here would bypass that proxy's credential admission.
        match routes.into_iter().next() {
            Some(straumr_proxy::Route::Proxy(proxy)) => Ok(Some(proxy)),
            Some(straumr_proxy::Route::Direct) => Ok(None),
            None => Err(io::Error::other("no route to target")),
        }
    }

    pub(crate) async fn route(
        &self,
        url: &url::Url,
        headers: &http::HeaderMap,
    ) -> Result<Option<Route>, crate::Error> {
        let target = Target::from_url(url).map_err(|e| crate::Error::InvalidRequest {
            field: "url",
            detail: e.to_string(),
        })?;
        let Some(mut proxy) = self
            .select(target)
            .await
            .map_err(|e| crate::Error::Network {
                message: "proxy lookup failed".into(),
                transmission_state: crate::TransmissionState::Unsent,
                source: Some(Box::new(e)),
            })?
        else {
            return Ok(None);
        };
        let forward = url.scheme() == "http" && !proxy.scheme().is_socks();
        let mut key = proxy.has_credentials().then(|| proxy.clone());
        if forward && let Some(auth) = headers.get(http::header::PROXY_AUTHORIZATION) {
            proxy = proxy
                .with_header("Proxy-Authorization", auth.as_bytes())
                .map_err(|e| crate::Error::InvalidRequest {
                    field: "Proxy-Authorization",
                    detail: e.to_string(),
                })?;
            key = None;
        }
        Ok(Some(Route {
            key,
            forward,
            proxy,
        }))
    }

    /// Whether the route's credential is latched as refused.
    pub(crate) fn is_rejected(&self, key: &RouteKey) -> bool {
        self.rejections().rejected.contains(key)
    }

    /// Admit one dial through `key`, or `None` when it is latched. Read at the
    /// final check before dispatch, so the epoch is the one the dial runs in.
    pub(crate) fn admit(&self, key: &RouteKey) -> Option<Admission> {
        let rejections = self.rejections();
        (!rejections.rejected.contains(key)).then(|| Admission {
            key: key.clone(),
            epoch: rejections.epoch,
        })
    }

    /// Latch the admission's credential as refused by its proxy.
    pub(crate) fn reject(&self, admission: &Admission) {
        let mut rejections = self.rejections();
        if rejections.epoch == admission.epoch && !rejections.rejected.contains(&admission.key) {
            rejections.rejected.push(admission.key.clone());
        }
    }

    /// Forget every refusal and start a new admission epoch.
    pub(crate) fn clear_rejections(&self) {
        let mut rejections = self.rejections();
        rejections.epoch = rejections.epoch.wrapping_add(1);
        rejections.rejected.clear();
    }

    fn rejections(&self) -> std::sync::MutexGuard<'_, Rejections> {
        // The guarded data is plain bookkeeping with no invariant a panic
        // mid-update could break, so a poisoned lock is still usable.
        self.rejections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Async transport beneath an upgrade, possibly including TLS to a proxy.
pub trait TunnelIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelIo for T {}

/// Direct TCP or an established proxy tunnel. Origin TLS is applied by caller.
pub type TunnelStream = Pin<Box<dyn TunnelIo>>;

impl crate::AccountNet {
    /// Build upgrade TLS with the owning HTTP client's trust configuration.
    pub fn upgrade_tls_connector(&self) -> Result<crate::tls::TlsConnector, crate::tls::TlsError> {
        Ok(self.inner.net.inner.tls.clone())
    }

    /// Open the raw connection used by a WebSocket upgrade or caller-managed
    /// HTTP(S) session, using this Net's routing snapshot. This does not send an
    /// origin request or perform origin TLS. A selected HTTP(S) proxy receives
    /// CONNECT, never origin auth. Unsupported proxy protocols, including
    /// SOCKS, fail closed rather than bypassing the proxy. TLS and CONNECT
    /// refusal errors retain a [`TunnelError`] source. A connection that timed
    /// out is `TimedOut`, also below TLS to the proxy.
    pub async fn connect_tunnel(&self, destination: &str) -> io::Result<TunnelStream> {
        let dispatch = std::sync::Arc::clone(self.inner.net.dispatch());
        self.connect_tunnel_with(destination, move |host, port| dispatch.dial(host, port))
            .await
    }

    async fn connect_tunnel_with<F, Fut>(
        &self,
        destination: &str,
        mut dial: F,
    ) -> io::Result<TunnelStream>
    where
        F: FnMut(String, u16) -> Fut,
        Fut: std::future::Future<Output = io::Result<TunnelStream>>,
    {
        let connect = async {
            self.inner.net.check_usable().map_err(io::Error::other)?;
            let uri = upgrade_destination(destination)?;
            let routing = &self.inner.net.inner.proxy;
            let Some(proxy) = routing.select(uri.clone()).await? else {
                return dial(uri.host(), uri.port()).await;
            };
            if proxy.scheme().is_socks() {
                return Err(io::Error::other("upgrade proxy requires HTTP or HTTPS"));
            }
            // A latched credential is never dialed again: fail with the same
            // refusal the proxy gave, before any byte leaves.
            let admission = match proxy.has_credentials().then_some(&proxy) {
                Some(key) => match routing.admit(key) {
                    Some(admission) => Some(admission),
                    None => {
                        return Err(io::Error::other(TunnelError::ProxyAuthenticationRequired));
                    }
                },
                None => None,
            };
            let mut handshake = Handshake::new(&proxy, &uri).map_err(tunnel_error)?;
            loop {
                let tcp = dial(proxy.host(), proxy.port()).await?;
                let over_tls = proxy.scheme() == Scheme::Https;
                let mut stream: TunnelStream = if over_tls {
                    Box::pin(
                        self.inner
                            .net
                            .inner
                            .tls
                            .connect(&proxy.host(), tcp)
                            .await
                            .map_err(proxy_tls_error)?,
                    )
                } else {
                    tcp
                };
                let mut progress = establish_connect(&mut stream, &mut handshake).await;
                if over_tls {
                    progress = progress.map_err(proxy_stream_error);
                }
                match progress {
                    Ok(straumr_proxy::Progress::Open) => return Ok(stream),
                    Ok(straumr_proxy::Progress::Reconnect) => handshake.reconnected(),
                    Err(error) => {
                        if let Some(admission) = &admission
                            && matches!(
                                error
                                    .get_ref()
                                    .and_then(|s| s.downcast_ref::<TunnelError>()),
                                Some(TunnelError::ProxyAuthenticationRequired)
                            )
                        {
                            routing.reject(admission);
                        }
                        return Err(error);
                    }
                }
            }
        };
        // Limited here, not in the stored config: `Net::config` returns what
        // the caller set, and the driver takes any duration.
        let timeout = self.inner.net.inner.config.connect_timeout;
        match timeout.map(crate::time_limit::bounded) {
            Some(timeout) => tokio::time::timeout(timeout, connect).await.map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "upgrade connection timed out")
            })?,
            None => connect.await,
        }
    }
}

fn upgrade_destination(destination: &str) -> io::Result<Target> {
    let mut url = url::Url::parse(destination).map_err(io::Error::other)?;
    let scheme = match url.scheme() {
        "ws" | "http" => "http",
        "wss" | "https" => "https",
        _ => return Err(io::Error::other("unsupported upgrade scheme")),
    };
    url.set_scheme(scheme)
        .map_err(|()| io::Error::other("invalid upgrade scheme"))?;
    Target::from_url(&url).map_err(io::Error::other)
}

fn tunnel_error(error: straumr_proxy::Error) -> io::Error {
    use straumr_proxy::Error;
    match error {
        Error::AuthenticationRejected { .. }
        | Error::AuthenticationRequired
        | Error::LoginDenied(_) => io::Error::other(TunnelError::ProxyAuthenticationRequired),
        Error::Refused { status } => io::Error::other(TunnelError::ProxyRefused {
            status: status.as_u16(),
        }),
        other => io::Error::other(other),
    }
}

// Let straumr own framing, challenge parsing and read-ahead limits.
// Drive it on the socket supplied by Dispatch, including scripted peers.
async fn establish_connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    handshake: &mut Handshake,
) -> io::Result<straumr_proxy::Progress> {
    let mut buf = [0; 1024];
    loop {
        match handshake.step() {
            Step::Send(bytes) => {
                stream.write_all(bytes).await?;
                let sent = bytes.len();
                handshake.sent(sent);
            }
            Step::Flush => {
                stream.flush().await?;
                handshake.flushed();
            }
            Step::Login => handshake.log_in().map_err(tunnel_error)?,
            Step::Receive(max) => {
                let len = max.min(buf.len());
                let n = stream.read(&mut buf[..len]).await?;
                if n == 0 {
                    return Err(tunnel_error(handshake.eof()));
                }
                handshake.received(&buf[..n]).map_err(tunnel_error)?;
            }
            Step::Open => return Ok(straumr_proxy::Progress::Open),
            Step::Reconnect => return Ok(straumr_proxy::Progress::Reconnect),
            Step::Failed => return Err(io::Error::other("failed CONNECT handshake")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routing() -> Arc<Routing> {
        Arc::new(
            Routing::new(Some(&ProxyConfig {
                http: "http://user:pass@proxy.test:8080".into(),
                https: "https://user:pass@secure-proxy.test:8443".into(),
                no_proxy: "internal.test,127.0.0.0/8,::1".into(),
            }))
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn routing_snapshot_preserves_auth_and_bypass() {
        let routing = routing();
        for (url, expected) in [
            ("http://mail.test/", "http://user:pass@proxy.test:8080"),
            (
                "https://mail.test/",
                "https://user:pass@secure-proxy.test:8443",
            ),
        ] {
            let target = Target::parse(url).unwrap();
            let proxy = routing.select(target).await.unwrap().unwrap();
            assert_eq!(proxy, Proxy::parse(expected).unwrap());
        }
        let direct = Routing::new(Some(&ProxyConfig::default())).unwrap();
        assert!(
            direct
                .select(Target::parse("https://mail.test/").unwrap())
                .await
                .unwrap()
                .is_none()
        );
        for url in [
            "https://internal.test/",
            "http://127.0.0.2/",
            "https://[::1]/",
        ] {
            assert!(
                routing
                    .select(Target::parse(url).unwrap())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    /// A refusal received by an attempt admitted before the user cleared the
    /// latch cannot relatch the route; one admitted after it can.
    #[tokio::test]
    async fn a_refusal_from_before_a_clear_does_not_relatch() {
        let routing = routing();
        let url = url::Url::parse("https://mail.test/").unwrap();
        let key = routing
            .route(&url, &http::HeaderMap::new())
            .await
            .unwrap()
            .and_then(|route| route.key)
            .expect("credentialed route");
        let stale = routing.admit(&key).expect("unlatched");
        routing.clear_rejections();
        routing.reject(&stale);
        assert!(
            routing.admit(&key).is_some(),
            "the late refusal was discarded"
        );
        let current = routing.admit(&key).unwrap();
        routing.reject(&current);
        assert!(routing.admit(&key).is_none());
        assert!(routing.is_rejected(&key));
    }

    /// Only a credential this Net sends is latched. No credential, or a
    /// caller's own Proxy-Authorization on the forward path, has no key;
    /// on CONNECT the configured credential is sent regardless of the header.
    #[tokio::test]
    async fn only_the_nets_own_proxy_credential_is_latchable() {
        let mut caller_auth = http::HeaderMap::new();
        caller_auth.insert(
            http::header::PROXY_AUTHORIZATION,
            http::HeaderValue::from_static("Basic Y2FsbGVyOnB3"),
        );
        let routing = routing();
        let plain = url::Url::parse("http://mail.test/").unwrap();
        let secure = url::Url::parse("https://mail.test/").unwrap();
        let forward = routing.route(&plain, &caller_auth).await.unwrap().unwrap();
        assert!(forward.forward && forward.key.is_none());
        let connect = routing.route(&secure, &caller_auth).await.unwrap().unwrap();
        assert!(!connect.forward && connect.key.is_some());
        assert!(
            routing
                .route(&plain, &http::HeaderMap::new())
                .await
                .unwrap()
                .unwrap()
                .key
                .is_some()
        );

        let anonymous = Routing::new(Some(&ProxyConfig {
            https: "http://proxy.test:8080".into(),
            ..ProxyConfig::default()
        }))
        .unwrap();
        assert!(
            anonymous
                .route(&secure, &http::HeaderMap::new())
                .await
                .unwrap()
                .unwrap()
                .key
                .is_none()
        );
    }

    /// The upgrade tunnel shares the latch: a CONNECT 407 there latches, and
    /// the next upgrade fails with the same refusal without dialing.
    #[tokio::test]
    async fn a_tunnel_407_latches_and_the_next_upgrade_never_dials() {
        let config = crate::NetConfig {
            proxy: Some(ProxyConfig {
                https: "http://user:pass@proxy.test:8080".into(),
                ..ProxyConfig::default()
            }),
            ..crate::NetConfig::default()
        };
        let net = crate::Net::new(config).unwrap();
        let account = net.attach_account(
            crate::AccountId("latch-upgrade-test".into()),
            crate::AccountSpec::new(None),
        );
        let (client, mut server) = tokio::io::duplex(1024);
        let mut client = Some(client);
        let dial = |_: String, _| {
            let stream = client.take().expect("one dial");
            async move { Ok(Box::pin(stream) as TunnelStream) }
        };
        let peer = async {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(server.read_u8().await.unwrap());
            }
            server
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        };
        let caller = async {
            account
                .connect_tunnel_with("wss://mail.test/push", dial)
                .await
        };
        let (_, first) = tokio::join!(peer, caller);
        let refused = |result: io::Result<TunnelStream>| {
            let Err(error) = result else {
                panic!("the proxy refused");
            };
            matches!(
                error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<TunnelError>()),
                Some(TunnelError::ProxyAuthenticationRequired)
            )
        };
        assert!(refused(first));
        let no_dial = |_: String, _| async {
            Err::<TunnelStream, _>(io::Error::other("dialed a latched proxy"))
        };
        assert!(refused(
            account
                .connect_tunnel_with("wss://mail.test/push", no_dial)
                .await
        ));
    }

    /// Tokio can add `last` to its clock, but cannot round the sum up to a
    /// whole millisecond. The dial has to wait, or no timer is armed.
    #[tokio::test(start_paused = true)]
    async fn a_huge_connect_timeout_is_a_very_late_one_for_an_upgrade() {
        let now = tokio::time::Instant::now();
        // Retry hints deliberately leave room for timer rounding.
        let mut edge = now;
        let mut step = std::time::Duration::MAX;
        while !step.is_zero() {
            if let Some(next) = edge.checked_add(step) {
                edge = next;
            }
            step /= 2;
        }
        assert!(
            edge.checked_add(std::time::Duration::from_nanos(999_999))
                .is_none()
        );
        let last = edge - now;
        // That one goes first: each dial moves the clock it was computed from.
        for timeout in [last, std::time::Duration::MAX] {
            let net = crate::Net::new(crate::NetConfig {
                proxy: Some(ProxyConfig::default()),
                connect_timeout: Some(timeout),
                ..crate::NetConfig::default()
            })
            .unwrap();
            assert_eq!(net.config().connect_timeout, Some(timeout));
            let account = net.attach_account(
                crate::AccountId("huge-connect-timeout".into()),
                crate::AccountSpec::new(None),
            );
            let dial = |_: String, _| async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Err::<TunnelStream, _>(io::Error::other("dialed"))
            };
            let Err(error) = account
                .connect_tunnel_with("wss://mail.test/push", dial)
                .await
            else {
                panic!("the dial failed");
            };
            assert_eq!(error.to_string(), "dialed");
        }
    }

    #[tokio::test]
    async fn custom_proxy_preserves_percent_encoded_credentials() {
        let routing = Routing::new(Some(&ProxyConfig {
            http: "http://u%2540:p%2525@proxy.test:8080".into(),
            ..ProxyConfig::default()
        }))
        .unwrap();
        let target = Target::parse("http://mail.test/").unwrap();
        let proxy = routing.select(target.clone()).await.unwrap().unwrap();
        let handshake = Handshake::new(&proxy, &target).unwrap();
        let Step::Send(bytes) = handshake.step() else {
            panic!("CONNECT expected")
        };
        assert!(String::from_utf8_lossy(bytes).contains("Basic dSU0MDpwJTI1"));
    }

    #[test]
    fn proxy_config_constructor_starts_with_direct_routing() {
        let proxy = ProxyConfig::new();
        assert!(proxy.http.is_empty());
        assert!(proxy.https.is_empty());
        assert!(proxy.no_proxy.is_empty());
    }

    /// A socket whose reads fail once it is told so.
    struct Failing {
        socket: tokio::io::DuplexStream,
        with: Arc<std::sync::Mutex<Option<io::ErrorKind>>>,
    }

    impl AsyncRead for Failing {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            // First the socket, which wakes the reader when its peer goes.
            let read = Pin::new(&mut self.socket).poll_read(cx, buf);
            match *self.with.lock().unwrap() {
                Some(kind) => std::task::Poll::Ready(Err(kind.into())),
                None => read,
            }
        }
    }

    impl AsyncWrite for Failing {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            Pin::new(&mut self.socket).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_shutdown(cx)
        }
    }

    fn proxy_server(wants_certificate: bool) -> straumr_tls::tls::ServerConfig {
        use straumr_tls::{
            straumr_crypto::ec::{CurveId, EcdsaPrivateKey},
            tls::{ClientAuth, Identity, RootCertStore, ServerConfig, ServerPolicy, SigningKey},
            x509::{CertSigner, Certificate, DistinguishedName, Time, Validity},
        };
        let key = EcdsaPrivateKey::from_bytes(CurveId::P256, &[1; 32]).unwrap();
        let cert = Certificate::self_signed_general(
            &CertSigner::Ecdsa(&key),
            &DistinguishedName::common_name("proxy.test"),
            &Validity::new(
                Time::utc(2000, 1, 1, 0, 0, 0),
                Time::utc(2099, 1, 1, 0, 0, 0),
            ),
            1,
            true,
            &["proxy.test"],
        )
        .unwrap();
        let der = cert.to_der().to_vec();
        let id = Identity::new(vec![der.clone()], SigningKey::Ecdsa(key)).unwrap();
        let mut config = ServerConfig::builder(ServerPolicy::public(), id);
        if wants_certificate {
            let mut roots = RootCertStore::new();
            roots.add_der(der).unwrap();
            config = config.client_auth(ClientAuth::new(roots, true).unwrap());
        }
        config.build().unwrap()
    }

    /// Where the connection to the HTTPS proxy fails, and how.
    enum Fault {
        InHandshake(io::ErrorKind),
        NoClientCertificate,
        AfterConnect(io::ErrorKind),
        Dropped,
        Answers(&'static [u8]),
    }

    async fn https_tunnel_error(fault: Fault) -> io::Error {
        use straumr_tls::{TlsStream, tls::Connection};
        let mut config = crate::NetConfig::new();
        config.dangerous_accept_invalid_certs = true;
        config.proxy = Some(ProxyConfig {
            https: "https://user:pass@proxy.test:8443".into(),
            ..ProxyConfig::default()
        });
        let account = crate::Net::new(config).unwrap().attach_account(
            crate::AccountId("https-proxy-test".into()),
            crate::AccountSpec::new(None),
        );
        let (socket, peer) = tokio::io::duplex(16384);
        let with = Arc::new(std::sync::Mutex::new(None));
        let mut socket = Some(Failing {
            socket,
            with: Arc::clone(&with),
        });
        let dial = |_: String, _| {
            let stream = socket.take().expect("one dial");
            async move { Ok(Box::pin(stream) as TunnelStream) }
        };
        let proxy = async move {
            let server = proxy_server(matches!(fault, Fault::NoClientCertificate));
            if let Fault::InHandshake(kind) = fault {
                *with.lock().unwrap() = Some(kind);
                return;
            }
            let opened = TlsStream::new_async(peer, Connection::server(&server)).await;
            if matches!(fault, Fault::NoClientCertificate) {
                assert!(opened.is_err(), "the client has no certificate");
                return;
            }
            let mut stream = opened.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            match fault {
                Fault::AfterConnect(kind) => *with.lock().unwrap() = Some(kind),
                Fault::Answers(answer) => {
                    stream.write_all(answer).await.unwrap();
                    stream.flush().await.unwrap();
                }
                _ => {}
            }
        };
        let tunnel = account.connect_tunnel_with("wss://mail.test/push", dial);
        let (tunnel, ()) = tokio::join!(tunnel, proxy);
        tunnel.err().expect("no tunnel")
    }

    fn refusal(error: &io::Error) -> Option<&TunnelError> {
        error.get_ref()?.downcast_ref()
    }

    /// The handshake of TLS 1.3 is over for the client before the proxy looks
    /// at the certificate it asked for, so its refusal meets CONNECT.
    #[tokio::test(start_paused = true)]
    async fn tls_to_the_proxy_can_fail_during_connect() {
        let error = https_tunnel_error(Fault::NoClientCertificate).await;
        let Some(TunnelError::ProxyTls { source }) = refusal(&error) else {
            panic!("a TLS alert is no network failure: {error:?}");
        };
        // What JMAP takes its label from.
        assert!(source.is::<crate::tls::TlsError>());
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_connection_that_timed_out_is_a_timeout_in_every_phase() {
        use io::ErrorKind::TimedOut;
        for fault in [Fault::InHandshake(TimedOut), Fault::AfterConnect(TimedOut)] {
            let error = https_tunnel_error(fault).await;
            assert_eq!(error.kind(), TimedOut, "{error:?}");
            assert!(error.get_ref().is_some(), "the original is kept");
            assert!(refusal(&error).is_none());
        }
    }

    /// A broken connection means that TLS was not established, or that an
    /// established session lost its transport, which is no fault of TLS.
    #[tokio::test(start_paused = true)]
    async fn a_broken_proxy_connection_is_tls_only_in_the_handshake() {
        use io::ErrorKind::{ConnectionReset, UnexpectedEof};
        let error = https_tunnel_error(Fault::InHandshake(ConnectionReset)).await;
        assert!(matches!(
            refusal(&error),
            Some(TunnelError::ProxyTls { .. })
        ));
        for (fault, kind) in [
            (Fault::AfterConnect(ConnectionReset), ConnectionReset),
            (Fault::Dropped, UnexpectedEof),
        ] {
            let error = https_tunnel_error(fault).await;
            assert_eq!(error.kind(), kind, "{error:?}");
            assert!(refusal(&error).is_none(), "{error:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_over_tls_stays_one() {
        let error = https_tunnel_error(Fault::Answers(b"HTTP/1.1 407 No\r\n\r\n")).await;
        assert!(matches!(
            refusal(&error),
            Some(TunnelError::ProxyAuthenticationRequired)
        ));
        let error = https_tunnel_error(Fault::Answers(b"HTTP/1.1 502 No\r\n\r\n")).await;
        assert!(matches!(
            refusal(&error),
            Some(TunnelError::ProxyRefused { status: 502 })
        ));
    }

    #[tokio::test]
    async fn injected_net_owns_upgrade_routing() {
        let config = crate::NetConfig {
            proxy: Some(ProxyConfig {
                http: "http://proxy.test:8080".into(),
                https: "https://secure-proxy.test:8443".into(),
                no_proxy: "internal.test".into(),
            }),
            ..crate::NetConfig::default()
        };
        let net = crate::Net::new(config).unwrap();
        let account = net.attach_account(
            crate::AccountId("upgrade-test".into()),
            crate::AccountSpec::new(None),
        );
        for (destination, expected) in [
            ("ws://mail.test/push", Some("http://proxy.test:8080/")),
            (
                "WSS://mail.test/push",
                Some("https://secure-proxy.test:8443/"),
            ),
            ("wss://internal.test/push", None),
        ] {
            let uri = upgrade_destination(destination).unwrap();
            let route = account.inner.net.inner.proxy.select(uri).await.unwrap();
            assert_eq!(route, expected.map(|s| Proxy::parse(s).unwrap()));
        }
        assert!(upgrade_destination("ftp://mail.test/").is_err());
    }

    #[tokio::test]
    async fn account_connector_dials_proxy_or_direct_from_its_snapshot() {
        let config = crate::NetConfig {
            proxy: Some(ProxyConfig {
                https: "http://user:pass@proxy.test:8080".into(),
                no_proxy: "internal.test".into(),
                ..ProxyConfig::default()
            }),
            ..crate::NetConfig::default()
        };
        let net = crate::Net::new(config).unwrap();
        let account = net.attach_account(
            crate::AccountId("dial-test".into()),
            crate::AccountSpec::new(None),
        );
        for (destination, expected_host, expected_port, proxied) in [
            ("wss://mail.test/push", "proxy.test", 8080, true),
            ("wss://internal.test/push", "internal.test", 443, false),
        ] {
            let (client, mut server) = tokio::io::duplex(1024);
            let mut client = Some(client);
            let dial = |host: String, port| {
                assert_eq!(host, expected_host);
                assert_eq!(port, expected_port);
                let stream = client.take().expect("one dial");
                async move { Ok(Box::pin(stream) as TunnelStream) }
            };
            let peer = async {
                if proxied {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(server.read_u8().await.unwrap());
                    }
                    assert_eq!(request, b"CONNECT mail.test:443 HTTP/1.1\r\nHost: mail.test:443\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n");
                    server.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                }
                server.write_all(b"origin").await.unwrap();
            };
            let caller = async {
                let mut stream = account
                    .connect_tunnel_with(destination, dial)
                    .await
                    .unwrap();
                let mut payload = [0; 6];
                stream.read_exact(&mut payload).await.unwrap();
                assert_eq!(&payload, b"origin");
            };
            tokio::join!(peer, caller);
        }
    }

    #[tokio::test]
    async fn connect_sends_only_proxy_auth_and_preserves_tunnel_bytes() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let proxy = Proxy::parse("http://user:pass@proxy.test").unwrap();
        let mut handshake =
            Handshake::new(&proxy, &Target::new("https", "::1", 443).unwrap()).unwrap();
        let peer = async {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(server.read_u8().await.unwrap());
            }
            assert_eq!(request, b"CONNECT [::1]:443 HTTP/1.1\r\nHost: [::1]:443\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n");
            server.write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 Connection established\r\n\r\ntunnel").await.unwrap();
        };
        let caller = async {
            let progress = establish_connect(&mut client, &mut handshake)
                .await
                .unwrap();
            assert_eq!(progress, straumr_proxy::Progress::Open);
            let mut bytes = [0; 6];
            client.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"tunnel");
        };
        tokio::join!(peer, caller);
    }

    /// The transport holds what is written until it is flushed, as TLS can,
    /// and the proxy wants Digest, which takes a second CONNECT.
    #[tokio::test(start_paused = true)]
    async fn connect_flushes_each_request_and_answers_a_digest_challenge() {
        let (client, mut server) = tokio::io::duplex(4096);
        let mut client = tokio::io::BufStream::new(client);
        let proxy = Proxy::parse("http://user:pass@proxy.test").unwrap();
        let target = Target::parse("https://mail.test").unwrap();
        let mut handshake = Handshake::new(&proxy, &target).unwrap();
        let peer = async {
            for (login, reply) in [
                (
                    "Basic ",
                    &b"HTTP/1.1 407 No\r\nProxy-Authenticate: Digest realm=\"r\", nonce=\"n\", qop=\"auth\", algorithm=SHA-256\r\nContent-Length: 0\r\n\r\n"[..],
                ),
                ("Digest ", b"HTTP/1.1 200 OK\r\n\r\ntunnel"),
            ] {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(server.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                let sent = format!("Proxy-Authorization: {login}");
                assert!(request.contains(&sent), "{request}");
                server.write_all(reply).await.unwrap();
            }
        };
        let caller = async {
            let progress = establish_connect(&mut client, &mut handshake)
                .await
                .unwrap();
            assert_eq!(progress, straumr_proxy::Progress::Open);
            let mut bytes = [0; 6];
            client.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"tunnel");
        };
        // Paused time ends the wait at once if both sides are stuck.
        let done = async { tokio::join!(peer, caller) };
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .expect("a request was never flushed");
    }

    #[tokio::test]
    async fn connect_classifies_authentication_and_other_proxy_refusals() {
        for (status, expected) in [
            (407, TunnelError::ProxyAuthenticationRequired),
            (403, TunnelError::ProxyRefused { status: 403 }),
        ] {
            let (mut client, mut server) = tokio::io::duplex(1024);
            let peer = async move {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(server.read_u8().await.unwrap());
                }
                let response = format!("HTTP/1.1 {status} Refused\r\n\r\n");
                server.write_all(response.as_bytes()).await.unwrap();
            };
            let caller = async {
                let error = match establish_connect(
                    &mut client,
                    &mut Handshake::new(
                        &Proxy::parse("http://proxy.test").unwrap(),
                        &Target::parse("https://mail.test").unwrap(),
                    )
                    .unwrap(),
                )
                .await
                {
                    Err(error) => error,
                    Ok(_) => panic!("proxy refusal unexpectedly established a tunnel"),
                };
                let tunnel_error = error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<TunnelError>())
                    .expect("CONNECT refusals expose a typed source");
                match (&expected, tunnel_error) {
                    (
                        TunnelError::ProxyAuthenticationRequired,
                        TunnelError::ProxyAuthenticationRequired,
                    ) => {}
                    (
                        TunnelError::ProxyRefused { status: expected },
                        TunnelError::ProxyRefused { status },
                    ) => assert_eq!(status, expected),
                    (expected, actual) => {
                        panic!("expected proxy refusal {expected:?}, got {actual:?}")
                    }
                }
            };
            tokio::join!(peer, caller);
        }
    }

    #[tokio::test]
    async fn selected_socks_proxy_fails_closed_before_dialing() {
        let config = crate::NetConfig {
            proxy: Some(ProxyConfig {
                https: "socks5://proxy.test:1080".into(),
                ..ProxyConfig::default()
            }),
            ..crate::NetConfig::default()
        };
        let net = crate::Net::new(config).unwrap();
        let account = net.attach_account(
            crate::AccountId("socks-upgrade-test".into()),
            crate::AccountSpec::new(None),
        );
        let dial =
            |_: String, _| async { Err::<TunnelStream, _>(io::Error::other("unexpected dial")) };
        let error = match account
            .connect_tunnel_with("wss://mail.test/push", dial)
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("unsupported proxy unexpectedly opened a tunnel"),
        };
        assert_eq!(error.to_string(), "upgrade proxy requires HTTP or HTTPS");
    }

    #[tokio::test]
    async fn connect_refuses_failure_eof_and_oversized_headers() {
        for response in [
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n".to_vec(),
            b"HTTP/1.1 200".to_vec(),
            vec![b'x'; 16 * 1024],
        ] {
            let (mut client, mut server) = tokio::io::duplex(32 * 1024);
            let peer = async move {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(server.read_u8().await.unwrap());
                }
                server.write_all(&response).await.unwrap();
                drop(server);
            };
            let caller = async {
                assert!(
                    establish_connect(
                        &mut client,
                        &mut Handshake::new(
                            &Proxy::parse("http://proxy.test").unwrap(),
                            &Target::parse("https://mail.test").unwrap()
                        )
                        .unwrap()
                    )
                    .await
                    .is_err()
                );
            };
            // Drop the peer after its write so a truncated reply produces EOF.
            tokio::join!(peer, caller);
        }
    }
}
