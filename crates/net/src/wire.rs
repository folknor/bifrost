//! One HTTP attempt. The exchange above this layer alone owns replay,
//! redirect admission, body ceilings and the response clocks.

use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::TryStreamExt;
use http::{HeaderMap, Method, header};
use straumr_http::{
    Client, Config, Connector, ErrorKind, IdlePool, LimitKind, LocalKind, NonZeroDuration,
    ProtocolPolicy, TlsPolicy,
};
use straumr_proxy::{HttpConnector, Network, Proxy, ProxyConnector, Resolver, SystemNetwork};

use crate::{
    ByteStream, Error, NetConfig, TransmissionState, proxy::Route, tls::TlsConnector,
    upload::UploadBody,
};

pub(crate) struct Request {
    pub client: Client,
    pub method: Method,
    pub url: url::Url,
    pub headers: HeaderMap,
    pub body: Option<UploadBody>,
    pub timeout: Option<Duration>,
}

pub(crate) type Response = http::Response<ByteStream>;

pub(crate) struct Clients {
    config: Config,
    tls: TlsPolicy,
    /// What dials the proxies. Tests put a scripted one here.
    network: Arc<dyn Network>,
    direct: Client,
    // Pool by actual proxy, including its credentials. A PAC result may
    // differ even for two paths at the same origin.
    pools: Mutex<Vec<ProxyPool>>,
}

struct ProxyPool {
    proxy: Proxy,
    /// The proxy latch's epoch when the client was made.
    epoch: u64,
    client: Client,
}

fn invalid(detail: impl ToString) -> Error {
    Error::InvalidRequest {
        field: "request",
        detail: detail.to_string(),
    }
}

impl Clients {
    pub fn new(net: &NetConfig, connector: TlsConnector) -> Result<Self, Error> {
        let tls = TlsPolicy::custom(move |name, alpn| {
            connector
                .client_config(name, alpn)
                .map_err(io::Error::other)
        })
        .require_extended_master_secret(net.require_extended_master_secret);
        let idle_pool = NonZeroDuration::new(net.pool_idle_timeout)
            .zip(NonZeroUsize::new(net.pool_max_idle_per_host))
            .map(|(timeout, max_per_host)| IdlePool {
                timeout,
                max_per_host,
            });
        let positive = |setting, time| {
            NonZeroDuration::new(time).ok_or_else(|| invalid(format!("{setting} must not be zero")))
        };
        let connect_timeout = net.connect_timeout.unwrap_or(Duration::MAX);
        // Without PINGs there is no answer to wait for, so any timeout will do.
        let (ping_interval, ping_timeout) =
            match NonZeroDuration::new(net.http2_keep_alive_interval) {
                Some(interval) => (
                    interval,
                    positive("http2_keep_alive_timeout", net.http2_keep_alive_timeout)?,
                ),
                None => (NonZeroDuration::MAX, NonZeroDuration::MAX),
            };
        let config = Config {
            connector: Arc::new(straumr_http::Direct(tls.clone())),
            // Cleartext stays HTTP/1.1. HTTP/2 there would be prior knowledge.
            protocol: ProtocolPolicy::NegotiateHttp2OverTls,
            redirects: straumr_http::Redirect::Manual,
            decode: false,
            // No driver ceiling on streaming or diagnostic drains. The
            // exchange enforces its own limits while delivering each chunk.
            wire_limit: straumr_http::WireBytes(u64::MAX),
            decoded_limit: straumr_http::DecodedBytes(u64::MAX),
            // Off, since net times headers and body reads itself. A request
            // brings what is left of its own total.
            head_timeout: Duration::MAX,
            idle_timeout: Duration::MAX,
            total_timeout: Duration::MAX,
            connect_timeout: positive("connect_timeout", connect_timeout)?,
            tcp_keepalive: net.tcp_keepalive,
            ping_interval,
            ping_timeout,
            idle_pool,
            // Bound live pumps separately from idle retention. Keep room
            // for foreground calls alongside unread streaming responses.
            max_connections_per_host: 256,
            limits: straumr_http::ClientLimits {
                connections: 1024,
                origins: 1024,
                h2_streams: 128,
                ..Default::default()
            },
            ..Config::default()
        };
        let direct = Client::try_tokio(config.clone()).map_err(|e| invalid(describe(&e)))?;
        Ok(Self {
            config,
            tls,
            network: Arc::new(SystemNetwork),
            direct,
            pools: Mutex::default(),
        })
    }

    /// `epoch` is that of the request's proxy admission, 0 without one. A
    /// client from an earlier epoch is replaced: its dials can have begun
    /// before the user cleared the latch, the driver gives a failed dial's
    /// error to every request that waits on it, and the old refusal would
    /// latch again under the new epoch. A client from a later epoch serves an
    /// older request too, whose own refusal does not latch.
    pub fn select(&self, route: Option<&Route>, epoch: u64) -> Client {
        let Some(route) = route else {
            return self.direct.clone();
        };
        let mut pools = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = pools.iter().position(|pool| pool.proxy == route.proxy) {
            if pools[index].epoch >= epoch {
                return pools[index].client.clone();
            }
            pools.swap_remove(index);
        }
        let mut config = self.config.clone();
        config.connector = Arc::new(Dial {
            proxy: route.proxy.clone(),
            tls: self.tls.clone(),
            network: Arc::clone(&self.network),
        });
        let client = Client::tokio(config);
        // A forward exchange always closes. Never cache a caller's
        // Proxy-Authorization or grow the pool list without bound for PAC.
        if !route.forward && pools.len() < 32 {
            pools.push(ProxyPool {
                proxy: route.proxy.clone(),
                epoch,
                client: client.clone(),
            });
        }
        client
    }
}

struct Dial {
    proxy: Proxy,
    tls: TlsPolicy,
    network: Arc<dyn Network>,
}

impl Connector for Dial {
    fn connect(&self, target: straumr_http::Target) -> straumr_http::Connect<'_> {
        Box::pin(async move {
            proxied(&self.proxy, &self.tls, &self.network)
                .connect(target)
                .await
        })
    }
}

fn proxied(proxy: &Proxy, tls: &TlsPolicy, network: &Arc<dyn Network>) -> HttpConnector {
    // A fresh connector has no second password latch or backoff.
    // The HTTP deadline bounds setup.
    let routes = ProxyConnector::new(Resolver::routes(vec![straumr_proxy::Route::Proxy(
        proxy.clone(),
    )]))
    .with_network(Arc::clone(network))
    .with_timeout(Duration::MAX)
    .with_proxy_tls(tls.clone())
    .with_origin_tls(tls.clone());
    // The proxy connector normally consumes a forward 407 as a login error.
    // Return the entire response head to the ledger instead. An upstream
    // proxy may already have relayed the write, and only CONNECT can set
    // our latch.
    HttpConnector::new(routes)
        .forward_http()
        .refusals_as_responses()
}

// DAV peers return hrefs with literal brackets and stray percent signs.
// Escape only bytes rejected by the driver's request-target grammar. A
// malformed escape denotes a literal percent. Keep existing escapes, even
// their hex case. Only this final serialization changes, so href identity,
// trace and redirect policy all see the server's spelling.
fn wire_url(url: &url::Url) -> std::borrow::Cow<'_, str> {
    use straumr_http_core::grammar::is_target_chars;
    use url::Position::{AfterQuery, BeforePath};

    let target = url[BeforePath..AfterQuery].as_bytes();
    if is_target_chars(target) {
        return std::borrow::Cow::Borrowed(&url[..AfterQuery]);
    }
    let mut escaped = url[..BeforePath].to_owned();
    for (i, &byte) in target.iter().enumerate() {
        if is_target_chars(&[byte])
            || (byte == b'%' && target.get(i..i + 3).is_some_and(is_target_chars))
        {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(percent_encoding::percent_encode_byte(byte));
        }
    }
    std::borrow::Cow::Owned(escaped)
}

impl Request {
    pub async fn send(mut self) -> Result<Response, Error> {
        let mut request = straumr_http::Request::new(self.method, &wire_url(&self.url))
            .map_err(|e| invalid(describe(&e)))?;
        // The driver owns framing. Verify a caller's assertion before
        // removing it, including duplicate lengths.
        let length = self.body.as_ref().map_or(0, UploadBody::len);
        for value in self.headers.get_all(header::CONTENT_LENGTH) {
            if value.to_str().ok().and_then(|s| s.parse::<u64>().ok()) != Some(length) {
                return Err(invalid("Content-Length disagrees with body"));
            }
        }
        self.headers.remove(header::CONTENT_LENGTH);
        self.headers.remove(header::PROXY_AUTHORIZATION);
        if self
            .headers
            .get(header::EXPECT)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"100-continue"))
        {
            self.headers.remove(header::EXPECT);
            request.expect_continue = true;
        }
        request.headers = self.headers;
        request.timeout = self.timeout;
        if let Some(body) = self.body {
            request.body = straumr_http::Body::tokio(body, Some(length));
        }
        let mut response = self.client.send(request).await.map_err(send_error)?;
        let status = response.status;
        let headers = std::mem::take(&mut response.headers);
        let body: ByteStream = Box::pin(response.bytes_stream().map_err(body_error));
        let mut result = http::Response::new(body);
        *result.status_mut() = status;
        *result.headers_mut() = headers;
        Ok(result)
    }
}

/// What failed, without foreign text. The driver's `Display` leaves out the
/// cause, so add the parts of it that quote nobody: a TLS error, a reason
/// from the driver's own closed lists, or the kind of an I/O error.
fn describe(error: &straumr_http::Error) -> String {
    if let Some((_, tls)) = error.tls() {
        return format!("{error}: {tls}");
    }
    let mut cause = std::error::Error::source(error);
    while let Some(source) = cause {
        if let Some(reason) = source.downcast_ref::<straumr_http::InvalidRequest>() {
            return format!("{error}: {reason}");
        }
        if let Some(reason) = source.downcast_ref::<straumr_http::InvalidSetting>() {
            return format!("{error}: {reason}");
        }
        if let Some(io) = source.downcast_ref::<io::Error>() {
            // What our own TLS factory said. io::Error::source skips it.
            if let Some(tls) = io
                .get_ref()
                .and_then(|e| e.downcast_ref::<crate::tls::TlsError>())
            {
                return format!("{error}: {tls}");
            }
            return format!("{error}: {}", io.kind());
        }
        cause = source.source();
    }
    error.to_string()
}

pub(crate) fn body_error(error: straumr_http::Error) -> Error {
    let transmission_state = TransmissionState::Acknowledged;
    if error.is_timeout() {
        Error::Timeout { transmission_state }
    } else {
        Error::Network {
            message: format!("response body chunk error: {}", describe(&error)),
            transmission_state,
            source: Some(Box::new(error)),
        }
    }
}

const EMS_REQUIRED: &str = "TLS 1.2 Extended Master Secret required";

/// True when the terminal HTTP handshake refused a TLS 1.2 peer without
/// RFC 7627 support. Applies to both origin and proxy handshakes.
#[must_use]
pub fn is_extended_master_secret_required(error: &Error) -> bool {
    matches!(error.terminal(), Error::Tls { message, .. } if message == EMS_REQUIRED)
}

// The shared Error::Tls has only a message and transmission state.
// Retain the fixed refusal code even for a credential URL, while still
// redacting history, request text and any foreign sources.
pub(crate) fn redact(error: Error) -> Error {
    let ems = is_extended_master_secret_required(&error);
    let mut redacted = error.redact_request_text();
    if ems {
        let mut terminal = &mut redacted;
        while let Error::AttemptHistory { source, .. } = terminal {
            terminal = source;
        }
        if let Error::Tls { message, .. } = terminal {
            *message = EMS_REQUIRED.into();
        }
    }
    redacted
}

/// Whether the TLS session could not be made for want of random numbers.
fn lacks_entropy(error: &straumr_http::Error) -> bool {
    if error.kind() != ErrorKind::TlsSetup {
        return false;
    }
    let mut cause = std::error::Error::source(error);
    while let Some(source) = cause {
        if let Some(io) = source.downcast_ref::<io::Error>() {
            return matches!(
                straumr_tls::tls::Error::of(io),
                Some(straumr_tls::tls::Error::Entropy(_))
            );
        }
        cause = source.source();
    }
    false
}

fn is_proxy_login_refusal(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ProxyAuthenticationRejected | ErrorKind::ProxyAuthenticationRequired
    )
}

/// Whether the proxy refused the login as the total deadline passed. The
/// driver reports the timeout then, with the refusal as its source.
fn login_refused_at_deadline(error: &straumr_http::Error) -> bool {
    error.kind() == ErrorKind::TotalTimeout
        && std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<straumr_http::Error>())
            .is_some_and(|cause| is_proxy_login_refusal(cause.kind()))
}

fn send_error(error: straumr_http::Error) -> Error {
    // The driver alone knows whether nobody acted on the request: nothing of
    // it was written, or an HTTP/2 server disowned it. An error that belongs
    // to no request proves nothing and counts as in flight.
    let transmission_state = if error.unprocessed() {
        TransmissionState::Unsent
    } else {
        TransmissionState::InFlight
    };
    match error.kind() {
        // A local encoding or size rejection repeats for the same input, and
        // so does a broken invariant. Every conversion that drops the
        // transmission state needs the guard: a request's body can fail after
        // its head was written. Limits on the response and pool pressure stay
        // in the network arm. TLS setup does not: the roots were loaded when
        // the Net was built, so what fails here is a name or a setting, or
        // else the system had no random numbers, which can pass.
        ErrorKind::Invalid
        | ErrorKind::TlsSetup
        | ErrorKind::Limit(
            LimitKind::UrlBytes
            | LimitKind::RequestFields
            | LimitKind::RequestFieldBytes
            | LimitKind::HeaderMap,
        )
        | ErrorKind::RequestBody
        | ErrorKind::Json
        | ErrorKind::Decode
        | ErrorKind::Resume
        | ErrorKind::Local(LocalKind::Invariant)
            if transmission_state == TransmissionState::Unsent && !lacks_entropy(&error) =>
        {
            invalid(describe(&error))
        }
        // A refusal that came with the deadline is still one. As a timeout it
        // would not latch, and the retry would send the rejected directory
        // password again, toward a lockout.
        kind if transmission_state == TransmissionState::Unsent
            && (is_proxy_login_refusal(kind) || login_refused_at_deadline(&error)) =>
        {
            Error::ProxyAuthentication
        }
        // Also when the deadline passed with it: no retry changes the peer.
        _ if matches!(
            error.tls(),
            Some((_, straumr_tls::tls::Error::ExtendedMasterSecretRequired))
        ) =>
        {
            Error::Tls {
                message: EMS_REQUIRED.into(),
                transmission_state,
            }
        }
        ErrorKind::OriginCertificate
        | ErrorKind::OriginTls
        | ErrorKind::ProxyCertificate
        | ErrorKind::ProxyTls => Error::Tls {
            message: describe(&error),
            transmission_state,
        },
        _ if error.is_timeout() => Error::Timeout { transmission_state },
        _ => Error::Network {
            message: describe(&error),
            transmission_state,
            source: Some(Box::new(error)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccountId, AccountSpec, Net};
    use straumr_http::{Error as DriverError, Protocol, Transport, TransportRoute};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    struct Peer(Mutex<Option<straumr_http::Result<Transport>>>);

    impl Connector for Peer {
        fn connect(&self, _: straumr_http::Target) -> straumr_http::Connect<'_> {
            let transport = self.0.lock().unwrap().take().expect("unexpected redial");
            Box::pin(async move { transport })
        }
    }

    // Replace only the final socket. Exercise the real HTTP pump, upload
    // reader, response stream, attempt ledger and replay policy together.
    fn account(transport: straumr_http::Result<Transport>) -> crate::AccountNet {
        let mut config = NetConfig::new();
        config.proxy = Some(Default::default());
        // No TLS runs here. This keeps the roots of the host, which it may
        // not have, from being read.
        config.dangerous_accept_invalid_certs = true;
        let mut net = Net::new(config).unwrap();
        let clients = &mut Arc::get_mut(&mut net.inner).unwrap().clients;
        let mut config = clients.config.clone();
        config.connector = Arc::new(Peer(Mutex::new(Some(transport))));
        clients.direct = Client::tokio(config);
        let mut spec = AccountSpec::new(None);
        spec.default_retry.max_attempts = 1;
        net.attach_account(AccountId("wire".into()), spec)
    }

    #[tokio::test(start_paused = true)]
    async fn exact_upload_manual_redirect_and_encoded_body() {
        let (client, mut peer) = tokio::io::duplex(2048);
        let account = account(Ok(Transport::origin(client.compat(), Protocol::Http1)));
        let server = async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(peer.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(head.starts_with("post /send http/1.1\r\n"));
            assert!(head.contains("\r\ncontent-length: 4\r\n"));
            assert!(!head.contains("accept-encoding"));
            assert!(!head.contains("proxy-authorization"));
            let mut data = [0; 4];
            peer.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"mail");
            peer.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /next\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\nX-Test: a\r\nX-Test: b\r\n\r\nraw").await.unwrap();
        };
        let request = account
            .post("http://example.test/send")
            .without_bearer_auth()
            .header("Proxy-Authorization", "Basic hidden")
            .header("Content-Length", "4")
            .body(bytes::Bytes::from_static(b"mail"))
            .follow_redirects(crate::FollowRedirects::Disabled)
            .send();
        let ((), response) = tokio::join!(server, request);
        let response = response.unwrap();
        assert_eq!(response.status, http::StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(response.headers.get_all("x-test").iter().count(), 2);
        assert_eq!(response.body, "raw");
        assert_eq!((response.bytes_out, response.bytes_in), (4, 3));
    }

    async fn reset(peer: &mut DuplexStream, early_hints: bool, code: u8) {
        let mut preface = [0; 24];
        peer.read_exact(&mut preface).await.unwrap();
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        peer.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();
        loop {
            let mut frame = [0; 9];
            peer.read_exact(&mut frame).await.unwrap();
            let size = u32::from_be_bytes([0, frame[0], frame[1], frame[2]]);
            peer.read_exact(&mut vec![0; size as usize]).await.unwrap();
            if frame[3] == 1 {
                assert_eq!(&frame[5..], &[0, 0, 0, 1]);
                if early_hints {
                    // :status 103, as a literal.
                    peer.write_all(b"\0\0\x05\x01\x04\0\0\0\x01\x08\x03103")
                        .await
                        .unwrap();
                }
                peer.write_all(&[0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, code])
                    .await
                    .unwrap();
                return;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refused_stream_is_unsent_and_post_replayable() {
        for (early_hints, code, expected) in [
            (false, 7, TransmissionState::Unsent),
            // Whoever sent hints had begun on it, whatever they say later.
            (true, 7, TransmissionState::InFlight),
            (false, 8, TransmissionState::InFlight),
            (false, 2, TransmissionState::InFlight),
        ] {
            let (client, mut peer) = tokio::io::duplex(4096);
            let account = account(Ok(Transport::origin(client.compat(), Protocol::Http2)));
            let request = account
                .post("https://upload.test/")
                .without_bearer_auth()
                .send();
            let ((), result) = tokio::join!(reset(&mut peer, early_hints, code), request);
            let error = result.err().expect("stream reset");
            assert!(
                matches!(error.terminal(), Error::Network { transmission_state, .. } if *transmission_state == expected),
                "{error:?}"
            );
            assert_eq!(
                crate::request::transport_error_is_replayable(error.terminal(), false),
                expected == TransmissionState::Unsent
            );
        }
    }

    // A name that TLS cannot verify stays one. Peer panics on a second dial.
    #[tokio::test(start_paused = true)]
    async fn an_unusable_tls_setting_is_local_and_never_retried() {
        let cause = TlsConnector::builder()
            .platform_roots(false)
            .build()
            .unwrap()
            .client_config("mail-.example", &[])
            .expect_err("not a reference name");
        let text = cause.to_string();
        let account = account(Err(DriverError::with_source(
            ErrorKind::TlsSetup,
            io::Error::other(cause),
        )));
        let error = account
            .get("https://mail-.example/")
            .without_bearer_auth()
            .retry(crate::RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            })
            .send()
            .await
            .err()
            .expect("TLS cannot be set up");
        let Error::InvalidRequest { detail, .. } = &error else {
            panic!("a setting is not a network failure: {error:?}");
        };
        assert!(detail.contains(&text), "{detail}");
    }

    // It fails in the same phase as an unusable setting, and can pass.
    #[tokio::test(start_paused = true)]
    async fn a_tls_session_without_entropy_stays_retryable() {
        let cause = straumr_tls::tls::Error::Entropy(
            straumr_tls::straumr_crypto::rng::RngError::Unavailable,
        );
        let account = account(Err(DriverError::with_source(
            ErrorKind::TlsSetup,
            io::Error::other(cause),
        )));
        let error = account
            .post("https://mail.test/send")
            .without_bearer_auth()
            .send()
            .await
            .err()
            .expect("no session");
        assert!(crate::request::transport_error_is_replayable(
            error.terminal(),
            false
        ));
    }

    /// Hands out one stream, for the proxy alone.
    struct ProxyWire(Mutex<Option<DuplexStream>>);

    impl Network for ProxyWire {
        fn lookup(&self, _: straumr_proxy::Lookup) -> straumr_proxy::Looking {
            Box::pin(async { Ok(straumr_proxy::Found::ByName) })
        }
        fn connect(&self, dial: straumr_proxy::Dial) -> straumr_proxy::Dialling {
            assert_eq!((dial.host(), dial.port()), ("proxy.test", 8080));
            let stream = self.0.lock().unwrap().take().expect("one connection");
            Box::pin(async { Ok(straumr_proxy::NetworkStream::new(stream.compat())) })
        }
    }

    /// Everything from the settings to the connector is that of production.
    /// Only the socket to the proxy is not.
    fn through_proxy(url: &str, forward: bool) -> (Request, DuplexStream) {
        let tls = TlsConnector::builder().platform_roots(false).build();
        let mut clients = Clients::new(&NetConfig::new(), tls.unwrap()).unwrap();
        let (stream, peer) = tokio::io::duplex(4096);
        clients.network = Arc::new(ProxyWire(Mutex::new(Some(stream))));
        let route = Route {
            key: None,
            proxy: Proxy::parse("http://proxy.test:8080").unwrap(),
            forward,
        };
        let request = Request {
            client: clients.select(Some(&route), 0),
            method: Method::GET,
            url: url::Url::parse(url).unwrap(),
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
        };
        (request, peer)
    }

    async fn head(peer: &mut DuplexStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(peer.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    /// Asked for HTTP/2, the connector would tunnel to port 80 instead, which
    /// proxies commonly refuse. The 407 has to come back as it is: the
    /// exchange classifies it, with the attempt recorded as answered.
    #[tokio::test(start_paused = true)]
    async fn a_cleartext_origin_is_forwarded_as_http1_and_its_407_returned() {
        let (request, mut peer) = through_proxy("http://mail.test/send?a=b", true);
        let server = async {
            let head = head(&mut peer).await;
            assert!(
                head.starts_with("GET http://mail.test/send?a=b HTTP/1.1\r\n"),
                "{head}"
            );
            peer.write_all(b"HTTP/1.1 407 No\r\nX-Proxy: seen\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        let ((), response) = tokio::join!(server, request.send());
        let response = response.unwrap();
        assert_eq!(response.status(), 407);
        assert_eq!(response.headers()["x-proxy"], "seen");
    }

    /// The other half: over TLS the origin is offered HTTP/2, under the name
    /// that was asked for.
    #[tokio::test(start_paused = true)]
    async fn a_tls_origin_is_tunnelled_to_and_offered_http2() {
        let (request, mut peer) = through_proxy("https://mail.test/send", false);
        let server = async move {
            let head = head(&mut peer).await;
            assert!(
                head.starts_with("CONNECT mail.test:443 HTTP/1.1\r\n"),
                "{head}"
            );
            peer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let mut peeker = straumr_tls::tls::ClientHelloPeeker::default();
            let mut seen = Vec::new();
            loop {
                seen.push(peer.read_u8().await.unwrap());
                if let Some(hello) = peeker.feed(&seen).unwrap() {
                    // The peer goes away here, which ends the request.
                    return hello;
                }
            }
        };
        let (hello, response) = tokio::join!(server, request.send());
        assert_eq!(hello.server_name.as_deref(), Some("mail.test"));
        assert_eq!(hello.alpn_protocols, [b"h2".to_vec(), b"http/1.1".to_vec()]);
        assert!(response.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn connect_407_through_driver_is_proxy_authentication() {
        for (kind, auth) in [
            (ErrorKind::ProxyAuthenticationRequired, true),
            (ErrorKind::ProxyAuthenticationRejected, true),
            (
                ErrorKind::ProxyRefused(http::StatusCode::INTERNAL_SERVER_ERROR),
                false,
            ),
        ] {
            let account = account(Err(DriverError::new(kind)));
            let result = account
                .post("https://mail.test/")
                .without_bearer_auth()
                .send()
                .await;
            let error = result.err().expect("CONNECT refused");
            if auth {
                assert!(matches!(error.terminal(), Error::ProxyAuthentication));
            } else {
                assert!(matches!(
                    error.terminal(),
                    Error::Network {
                        transmission_state: TransmissionState::Unsent,
                        ..
                    }
                ));
            }
        }
    }

    // The driver wraps what it found as the total deadline passed.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_at_the_total_deadline_is_no_mere_timeout() {
        use straumr_http::TlsPeer;
        use straumr_tls::tls::Error as TlsError;
        // Peer panics on a second dial, so a refusal must not be retried.
        async fn send(late: DriverError, max_attempts: u32) -> Error {
            account(Err(late))
                .post("https://mail.test/")
                .without_bearer_auth()
                .retry(crate::RetryPolicy {
                    max_attempts,
                    ..Default::default()
                })
                .send()
                .await
                .err()
                .expect("refused")
        }
        let behind =
            |kind| DriverError::with_source(ErrorKind::TotalTimeout, DriverError::new(kind));
        for kind in [
            ErrorKind::ProxyAuthenticationRequired,
            ErrorKind::ProxyAuthenticationRejected,
        ] {
            let error = send(behind(kind), 3).await;
            assert!(
                matches!(error.terminal(), Error::ProxyAuthentication),
                "{error:?}"
            );
        }
        let ems = TlsError::ExtendedMasterSecretRequired;
        let error = send(
            behind(ErrorKind::OriginTls).with_tls(TlsPeer::Origin, ems),
            3,
        )
        .await;
        assert!(is_extended_master_secret_required(&error), "{error:?}");
        let error = send(behind(ErrorKind::Connect), 1).await;
        assert!(
            matches!(error.terminal(), Error::Timeout { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn zero_times_are_refused_except_where_they_turn_pings_off() {
        let build = |connect, interval, timeout| {
            let mut config = NetConfig::new();
            config.connect_timeout = Some(Duration::from_secs(connect));
            config.http2_keep_alive_interval = Duration::from_secs(interval);
            config.http2_keep_alive_timeout = Duration::from_secs(timeout);
            let tls = TlsConnector::builder().platform_roots(false).build();
            Clients::new(&config, tls.unwrap())
        };
        assert!(build(0, 30, 10).is_err());
        assert!(build(10, 30, 0).is_err());
        let config = build(10, 0, 0).unwrap().config;
        assert_eq!(config.ping_interval.get(), Duration::MAX);
    }

    #[test]
    fn a_cleared_proxy_latch_gets_a_client_without_older_dials() {
        let clients = Clients::new(
            &NetConfig::new(),
            TlsConnector::builder()
                .platform_roots(false)
                .build()
                .unwrap(),
        )
        .unwrap();
        let proxy = Proxy::parse("http://user:pass@proxy.test:8080").unwrap();
        let route = Route {
            key: Some(proxy.clone()),
            proxy,
            forward: false,
        };
        let epochs = || {
            let pools = clients.pools.lock().unwrap();
            pools.iter().map(|pool| pool.epoch).collect::<Vec<_>>()
        };
        clients.select(Some(&route), 0);
        clients.select(Some(&route), 0);
        assert_eq!(epochs(), [0]);
        clients.select(Some(&route), 1);
        assert_eq!(epochs(), [1], "the old client is not reused");
        clients.select(Some(&route), 0);
        assert_eq!(epochs(), [1], "a late request does not bring it back");
    }

    // Through the client, which alone can say that nothing was sent.
    #[tokio::test(start_paused = true)]
    async fn handshake_refusals_are_unsent_and_keep_their_cause() {
        use straumr_http::TlsPeer;
        use straumr_tls::tls::{CertificateReason, Error as TlsError};
        for (peer, cause, ems) in [
            (
                TlsPeer::Origin,
                TlsError::ExtendedMasterSecretRequired,
                true,
            ),
            (TlsPeer::Proxy, TlsError::ExtendedMasterSecretRequired, true),
            (
                TlsPeer::Origin,
                TlsError::Certificate(CertificateReason::Expired.into()),
                false,
            ),
            (
                TlsPeer::Proxy,
                TlsError::Certificate(CertificateReason::Expired.into()),
                false,
            ),
        ] {
            let text = cause.to_string();
            let account = account(Err(DriverError::from_tls(peer, io::Error::other(cause))));
            let error = account
                .post("https://mail.test/")
                .without_bearer_auth()
                .send()
                .await
                .err()
                .expect("TLS refused");
            let Error::Tls {
                message,
                transmission_state: TransmissionState::Unsent,
            } = error.terminal()
            else {
                panic!("expected an unsent TLS failure, got {error:?}");
            };
            assert!(ems || message.contains(&text), "{message}");
            assert_eq!(is_extended_master_secret_required(&error), ems);
            assert_eq!(is_extended_master_secret_required(&redact(error)), ems);
        }
    }

    // TLS can fail after the handshake too, with the request already out.
    #[tokio::test(start_paused = true)]
    async fn a_tls_alert_after_the_request_is_in_flight() {
        use std::{pin::Pin, task::*};
        #[derive(Default)]
        struct Alerting {
            asked: bool,
            reader: Option<Waker>,
        }
        impl tokio::io::AsyncRead for Alerting {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                use straumr_tls::tls::{AlertDescription, Error as TlsError};
                if self.asked {
                    let alert = TlsError::AlertReceived(AlertDescription::InternalError);
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, alert)));
                }
                self.reader = Some(cx.waker().clone());
                Poll::Pending
            }
        }
        impl tokio::io::AsyncWrite for Alerting {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                self.asked = true;
                if let Some(reader) = self.reader.take() {
                    reader.wake();
                }
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let mut transport = Transport::origin(Alerting::default().compat(), Protocol::Http1);
        transport.tls_peer = Some(straumr_http::TlsPeer::Origin);
        let error = account(Ok(transport))
            .post("https://mail.test/send")
            .without_bearer_auth()
            .send()
            .await
            .err()
            .expect("the peer gave up");
        let terminal = error.terminal();
        assert!(
            matches!(
                terminal,
                Error::Tls {
                    transmission_state: TransmissionState::InFlight,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(!crate::request::transport_error_is_replayable(
            terminal, false
        ));
    }

    // The reader can be the response of another connection. Its TLS error is
    // not this peer's, and part of the request may be out.
    #[tokio::test(start_paused = true)]
    async fn a_failed_upload_reader_is_no_tls_failure_of_this_peer() {
        struct Failing;
        impl tokio::io::AsyncRead for Failing {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::Error::other(straumr_tls::tls::Error::BadRecordMac)))
            }
        }
        for (read, sent) in [(&b""[..], false), (&b"ma"[..], true)] {
            let (client, _peer) = tokio::io::duplex(2048);
            let mut transport = Transport::origin(client.compat(), Protocol::Http1);
            transport.tls_peer = Some(straumr_http::TlsPeer::Origin);
            let client = Client::tokio(Config {
                connector: Arc::new(Peer(Mutex::new(Some(Ok(transport))))),
                ..Config::default()
            });
            let mut request =
                straumr_http::Request::new(Method::POST, "https://mail.test/send").unwrap();
            request.body = straumr_http::Body::tokio(read.chain(Failing), Some(4));
            let error = client.send(request).await.expect_err("reader failed");
            assert_eq!(error.kind(), ErrorKind::RequestBody);
            assert!(
                error.tls().is_none(),
                "reader error attributed to the origin"
            );
            let error = send_error(error);
            // Half a message may have been acted on. Nothing at all was not.
            let expected = if sent {
                matches!(
                    error,
                    Error::Network {
                        transmission_state: TransmissionState::InFlight,
                        ..
                    }
                )
            } else {
                matches!(error, Error::InvalidRequest { .. })
            };
            assert!(expected, "sent {sent}: {error:?}");
        }
    }

    // bifrost follows the redirect itself, so the driver truthfully calls the
    // refused GET unprocessed. That must not say anything about the POST.
    #[tokio::test(start_paused = true)]
    async fn a_refused_hop_after_a_303_never_resends_the_post() {
        async fn frame(peer: &mut DuplexStream) -> ([u8; 9], Vec<u8>) {
            let mut head = [0; 9];
            peer.read_exact(&mut head).await.unwrap();
            let size = u32::from_be_bytes([0, head[0], head[1], head[2]]);
            let mut payload = vec![0; size as usize];
            peer.read_exact(&mut payload).await.unwrap();
            (head, payload)
        }
        let (client, mut peer) = tokio::io::duplex(8192);
        let account = account(Ok(Transport::origin(client.compat(), Protocol::Http2)));
        let seen = Mutex::new(Vec::new());
        let server = async {
            use straumr_http_core::h2::hpack::{Decoder, HeaderList};
            let mut decoder = Decoder::new(4096);
            let mut fields = HeaderList::new(8192);
            peer.read_exact(&mut [0; 24]).await.unwrap();
            peer.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();
            loop {
                let (head, block) = frame(&mut peer).await;
                if head[3] != 1 {
                    continue;
                }
                decoder.decode(&block, &mut fields).unwrap();
                let [method, path] = [":method", ":path"]
                    .map(|name| String::from_utf8(fields.get(name).unwrap().to_vec()).unwrap());
                seen.lock().unwrap().push(format!("{method} {path}"));
                let answer = if head[8] == 1 {
                    // :status 303 and location /done, as literals.
                    let mut answer = vec![0, 0, 13, 1, 5, 0, 0, 0, 1];
                    answer.extend(b"\x08\x03303\x0f\x1f\x05/done");
                    answer
                } else {
                    vec![0, 0, 4, 3, 0, 0, 0, 0, head[8], 0, 0, 0, 7]
                };
                peer.write_all(&answer).await.unwrap();
            }
        };
        let request = account
            .post("https://mail.test/send")
            .without_bearer_auth()
            .retry(crate::RetryPolicy {
                max_attempts: 2,
                ..Default::default()
            })
            .send();
        let error = tokio::select! {
            () = server => unreachable!("the peer serves forever"),
            result = request => result.err().expect("the GET was refused"),
        };
        assert_eq!(
            *seen.lock().unwrap(),
            ["POST /send", "GET /done", "GET /done"]
        );
        assert!(matches!(
            error.terminal(),
            Error::Network {
                transmission_state: TransmissionState::Unsent,
                ..
            }
        ));
        let Error::AttemptHistory { evidence, .. } = &error else {
            panic!("the answered POST was forgotten: {error:?}");
        };
        assert_eq!(evidence.verdict(), crate::CommitEvidence::MayHaveCommitted);
    }

    // Whether the refused login becomes an error or, as Dial asks of the
    // proxy connector, leaves the response alone.
    struct RejectingProxy {
        as_response: bool,
    }

    impl straumr_http::ForwardProxy for RejectingProxy {
        fn authorize(
            self: Box<Self>,
            _: &Method,
            _: &str,
        ) -> straumr_http::Result<straumr_http::PreparedForward> {
            Ok(straumr_http::PreparedForward {
                header: Some(http::HeaderValue::from_static("Basic proxy")),
                exchange: self,
            })
        }
    }

    impl straumr_http::ForwardExchange for RejectingProxy {
        fn before_write(&mut self) -> straumr_http::Result<()> {
            Ok(())
        }
        fn response(
            self: Box<Self>,
            _: straumr_http_core::Status,
            _: &[&[u8]],
            asked: straumr_http::Dispatch,
        ) -> straumr_http::Result<()> {
            assert_eq!(asked, straumr_http::Dispatch::Sent);
            if self.as_response {
                return Ok(());
            }
            Err(DriverError::new(ErrorKind::ProxyAuthenticationRejected))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn forward_refusal_keeps_the_response_head() {
        for as_response in [true, false] {
            let (client, mut peer) = tokio::io::duplex(2048);
            let mut transport = Transport::origin(client.compat(), Protocol::Http1);
            transport.route = TransportRoute::Forward(Box::new(RejectingProxy { as_response }));
            let account = account(Ok(transport));
            let server = async {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(peer.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                assert!(head.starts_with("post http://mail.test/send http/1.1"));
                assert!(head.contains("proxy-authorization: basic proxy"));
                peer.write_all(
                    b"HTTP/1.1 407 Refused\r\nProxy-Authenticate: Basic\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
            };
            // The test connector synthesizes forwarding on the direct pool,
            // so inspect the head before bifrost's route-specific 407 policy.
            let request = account
                .post("http://mail.test/send")
                .without_bearer_auth()
                .statuses_as_data([http::StatusCode::PROXY_AUTHENTICATION_REQUIRED])
                .send();
            let ((), response) = tokio::join!(server, request);
            if as_response {
                let response = response.unwrap();
                assert_eq!(response.status.as_u16(), 407);
                assert_eq!(response.headers[header::PROXY_AUTHENTICATE], "Basic");
                continue;
            }
            // As an error it must not pass for a CONNECT refusal, which
            // would claim that the write never left.
            let error = response.err().expect("login refused");
            assert!(
                matches!(
                    error.terminal(),
                    Error::Network {
                        transmission_state: TransmissionState::InFlight,
                        ..
                    }
                ),
                "{error:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dav_href_escapes_only_rejected_target_bytes() {
        const HREF: &str = "/dav/[team]/%2f%5Bitem%5d%xx.ics?ids[]=a+b&x=%2&y=%";
        let (client, mut peer) = tokio::io::duplex(2048);
        let account = account(Ok(Transport::origin(client.compat(), Protocol::Http1)));
        let server = async {
            for (line, response) in [
                (
                    "GET /dav/ HTTP/1.1",
                    format!("HTTP/1.1 302 Found\r\nLocation: {HREF}\r\nContent-Length: 0\r\n\r\n"),
                ),
                (
                    "GET /dav/%5Bteam%5D/%2f%5Bitem%5d%25xx.ics?ids%5B%5D=a+b&x=%252&y=%25 HTTP/1.1",
                    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nitem".into(),
                ),
            ] {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(peer.read_u8().await.unwrap());
                }
                assert_eq!(String::from_utf8(head).unwrap().lines().next(), Some(line));
                peer.write_all(response.as_bytes()).await.unwrap();
            }
        };
        let request = account
            .get("http://[::1]/dav/")
            .without_bearer_auth()
            .redirect_guard(|_, next| {
                assert_eq!(next.as_str(), format!("http://[::1]{HREF}"));
                true
            })
            .send();
        // Stop the peer if the driver rejects the request before writing.
        let ((), response) = tokio::try_join!(
            async {
                server.await;
                Ok(())
            },
            request
        )
        .unwrap();
        assert_eq!(response.body, "item");
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_request_is_local_and_never_retried() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let account = account(Err(DriverError::new(ErrorKind::Connect)));
        let attempts = Arc::new(AtomicUsize::new(0));
        let guard = Arc::clone(&attempts);
        let error = account
            .get("https://mail.test/")
            .without_bearer_auth()
            .header("X-Oversized", &"x".repeat(65536))
            .dispatch_guard(move || {
                guard.fetch_add(1, Ordering::SeqCst);
                true
            })
            .retry(crate::RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            })
            .send()
            .await
            .err()
            .expect("driver field budget exceeded");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(error, Error::InvalidRequest { .. }), "{error:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn response_limit_does_not_erase_a_possible_commit() {
        let (client, mut peer) = tokio::io::duplex(2048);
        let account = account(Ok(Transport::origin(client.compat(), Protocol::Http1)));
        let server = async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(peer.read_u8().await.unwrap());
            }
            let interim = b"HTTP/1.1 103 Early Hints\r\n\r\n";
            let count = usize::from(straumr_http::ClientLimits::default().interim) + 1;
            peer.write_all(&interim.repeat(count)).await.unwrap();
        };
        let request = account
            .post("https://mail.test/send")
            .without_bearer_auth()
            .send();
        let ((), response) = tokio::join!(server, request);
        let error = response.err().expect("interim limit");
        let Error::Network {
            transmission_state: TransmissionState::InFlight,
            source: Some(source),
            ..
        } = error.terminal()
        else {
            panic!("expected an in-flight failure, got {error:?}");
        };
        assert_eq!(
            source.downcast_ref::<DriverError>().unwrap().kind(),
            ErrorKind::Limit(LimitKind::InterimResponses)
        );
    }
}
