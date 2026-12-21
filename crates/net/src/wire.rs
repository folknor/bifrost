//! One HTTP attempt. The exchange above this layer alone owns replay,
//! redirect admission, body ceilings and the response clocks.

use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::TryStreamExt;
use http::{HeaderMap, Method, header};
use straumr_http::{
    Client, Config, Connector, ErrorKind, IdlePool, NonZeroDuration, Protocol, TlsPolicy,
};
use straumr_proxy::{HttpConnector, Proxy, ProxyConnector, Resolver};

use crate::{
    ByteStream, Error, NetConfig, TransmissionState, proxy::Route, tls::TlsConnector,
    upload::UploadBody,
};

// Match RequestDeadline's far future. Duration::MAX saturates to the
// last representable instant in straumr, then Tokio overflows rounding
// that instant up to a millisecond.
const DRIVER_HORIZON: Duration = Duration::from_secs(30 * 365 * 24 * 3600);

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
    direct: Client,
    // Pool by actual proxy, including its credentials. A PAC result may
    // differ even for two paths at the same origin.
    pools: Mutex<Vec<(Proxy, Client)>>,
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
        let config = Config {
            connector: Arc::new(Dial {
                proxy: None,
                tls: tls.clone(),
            }),
            protocol: Protocol::Http2,
            redirects: straumr_http::Redirect::Manual,
            decode: false,
            // No driver ceiling on streaming or diagnostic drains. The
            // exchange enforces its own limits while delivering each chunk.
            wire_limit: straumr_http::WireBytes(u64::MAX),
            body_limit: u64::MAX,
            head_timeout: DRIVER_HORIZON,
            idle_timeout: DRIVER_HORIZON,
            total_timeout: DRIVER_HORIZON,
            connect_timeout: net
                .connect_timeout
                .unwrap_or(DRIVER_HORIZON)
                .min(DRIVER_HORIZON),
            tcp_keepalive: Some(net.tcp_keepalive),
            ping_interval: NonZeroDuration::new(net.http2_keep_alive_interval),
            ping_timeout: net.http2_keep_alive_timeout,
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
        let direct = Client::try_tokio(config.clone()).map_err(invalid)?;
        Ok(Self {
            config,
            tls,
            direct,
            pools: Mutex::default(),
        })
    }

    pub fn select(&self, route: Option<&Route>) -> Client {
        let Some(route) = route else {
            return self.direct.clone();
        };
        let mut pools = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, client)) = pools.iter().find(|(proxy, _)| proxy == &route.proxy) {
            return client.clone();
        }
        let mut config = self.config.clone();
        config.connector = Arc::new(Dial {
            proxy: Some(route.proxy.clone()),
            tls: self.tls.clone(),
        });
        let client = Client::tokio(config);
        // A forward exchange always closes. Never cache a caller's
        // Proxy-Authorization or grow the pool list without bound for PAC.
        if !route.forward && pools.len() < 32 {
            pools.push((route.proxy.clone(), client.clone()));
        }
        client
    }
}

struct Dial {
    proxy: Option<Proxy>,
    tls: TlsPolicy,
}

impl Connector for Dial {
    fn connect(&self, mut target: straumr_http::Target) -> straumr_http::Connect {
        // Http2 is prior knowledge on cleartext. Offer it only over ALPN.
        if target.origin.url().scheme() == "http" {
            target.protocol = Protocol::Http1;
        }
        let Some(proxy) = &self.proxy else {
            return straumr_http::Direct(self.tls.clone()).connect(target);
        };
        // A fresh connector has no second password latch or backoff.
        // The HTTP deadline bounds setup. ProxyConnector adds its timeout
        // to Instant directly, so never pass Duration::MAX here.
        let routes = ProxyConnector::new(Resolver::routes(vec![straumr_proxy::Route::Proxy(
            proxy.clone(),
        )]))
        .with_timeout(DRIVER_HORIZON)
        .with_proxy_tls(self.tls.clone())
        .with_origin_tls(self.tls.clone());
        let dial = HttpConnector::new(routes).forward_http().connect(target);
        Box::pin(async move {
            let mut transport = dial.await?;
            if let Some(login) = transport.forward.take() {
                transport.forward = Some(Box::new(Forward(login)));
            }
            Ok(transport)
        })
    }
}

// The proxy connector normally consumes a forward 407 as a login error.
// Return the entire response head to the ledger instead. An upstream proxy
// may already have relayed the write, and only CONNECT can set our latch.
struct Forward(Box<dyn straumr_http::ForwardProxy>);

impl straumr_http::ForwardProxy for Forward {
    fn authorization(&self, method: &Method, uri: &str) -> Option<http::HeaderValue> {
        self.0.authorization(method, uri)
    }

    fn try_authorization(
        &self,
        method: &Method,
        uri: &str,
    ) -> straumr_http::Result<Option<http::HeaderValue>> {
        self.0.try_authorization(method, uri)
    }

    fn before_write(&mut self) -> straumr_http::Result<()> {
        self.0.before_write()
    }

    fn response(&mut self, _: straumr_http_core::Status, _: &[&[u8]]) -> straumr_http::Result<()> {
        Ok(())
    }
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
        let mut request =
            straumr_http::Request::new(self.method, &wire_url(&self.url)).map_err(invalid)?;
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
        request.timeout = self.timeout.map(|timeout| timeout.min(DRIVER_HORIZON));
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

fn timeout(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectTimeout
            | ErrorKind::IdleTimeout
            | ErrorKind::TotalTimeout
            | ErrorKind::HeadTimeout
            | ErrorKind::PingTimeout
    )
}

pub(crate) fn body_error(error: straumr_http::Error) -> Error {
    let transmission_state = TransmissionState::Acknowledged;
    if timeout(error.kind()) {
        Error::Timeout { transmission_state }
    } else {
        Error::Network {
            message: format!("response body chunk error: {error}"),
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

fn tls_message(error: &straumr_http::Error) -> String {
    let mut cause = std::error::Error::source(error);
    while let Some(source) = cause {
        // io::Error::source skips the wrapped TLS error itself.
        if let Some(tls) = source
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .and_then(|e| e.downcast_ref::<straumr_tls::tls::Error>())
        {
            if matches!(tls, straumr_tls::tls::Error::ExtendedMasterSecretRequired) {
                return EMS_REQUIRED.into();
            }
            return format!("{error}: {tls}");
        }
        cause = source.source();
    }
    error.to_string()
}

fn send_error(error: straumr_http::Error) -> Error {
    // Only use progress on errors returned by Client::send. A standalone
    // Error (including a body error) defaults to NotSent. REFUSED_STREAM
    // or an excluding GOAWAY proves non-processing even after a write.
    let transmission_state = if !error.redirected()
        && (error.dispatch() == straumr_http::Dispatch::NotSent
            || error.kind() == ErrorKind::Refused)
    {
        TransmissionState::Unsent
    } else {
        TransmissionState::InFlight
    };
    match error.kind() {
        // A local encoding or size rejection repeats for the same input.
        // Limit can also mean excessive interim responses *after* a write.
        // OriginLimit is temporary pool pressure and stays retryable.
        ErrorKind::Invalid
        | ErrorKind::Limit
        | ErrorKind::Upload
        | ErrorKind::Json
        | ErrorKind::Decode
        | ErrorKind::Resume
        | ErrorKind::Redirect
            if transmission_state == TransmissionState::Unsent =>
        {
            invalid(error)
        }
        ErrorKind::ProxyAuthenticationRejected | ErrorKind::ProxyAuthenticationRequired
            if transmission_state == TransmissionState::Unsent =>
        {
            Error::ProxyAuthentication
        }
        ErrorKind::OriginCertificate(_) | ErrorKind::OriginTls | ErrorKind::ProxyTls => {
            Error::Tls {
                message: tls_message(&error),
                transmission_state,
            }
        }
        kind if timeout(kind) => Error::Timeout { transmission_state },
        _ => Error::Network {
            message: error.to_string(),
            transmission_state,
            source: Some(Box::new(error)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccountId, AccountSpec, Net};
    use straumr_http::{Error as DriverError, Transport};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    struct Peer(Mutex<Option<straumr_http::Result<Transport>>>);

    impl Connector for Peer {
        fn connect(&self, _: straumr_http::Target) -> straumr_http::Connect {
            let transport = self.0.lock().unwrap().take().expect("unexpected redial");
            Box::pin(async move { transport })
        }
    }

    // Replace only the final socket. Exercise the real HTTP pump, upload
    // reader, response stream, attempt ledger and replay policy together.
    fn account(transport: straumr_http::Result<Transport>) -> crate::AccountNet {
        let mut config = NetConfig::new();
        config.proxy = Some(Default::default());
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

    async fn reset(peer: &mut DuplexStream, code: u8) {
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
                peer.write_all(&[0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, code])
                    .await
                    .unwrap();
                return;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refused_stream_is_unsent_and_post_replayable() {
        for (code, expected) in [
            (7, TransmissionState::Unsent),
            (8, TransmissionState::InFlight),
            (2, TransmissionState::InFlight),
        ] {
            let (client, mut peer) = tokio::io::duplex(4096);
            let account = account(Ok(Transport::origin(client.compat(), Protocol::Http2)));
            let request = account
                .post("https://upload.test/")
                .without_bearer_auth()
                .send();
            let ((), result) = tokio::join!(reset(&mut peer, code), request);
            let error = result.err().expect("stream reset");
            assert!(
                matches!(error.terminal(), Error::Network { transmission_state, .. } if *transmission_state == expected),
                "{error:?}"
            );
            assert_eq!(
                crate::request::transport_error_is_replayable(error.terminal(), false),
                code == 7
            );
        }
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

    #[test]
    fn ems_refusal_survives_proxy_and_io_wrapping() {
        let source = io::Error::other(straumr_tls::tls::Error::ExtendedMasterSecretRequired);
        let error = DriverError::with_source(
            ErrorKind::OriginTls,
            straumr_proxy::Error::OriginTls(source),
        );
        let error = redact(send_error(error));
        assert!(is_extended_master_secret_required(&error));
        assert!(matches!(
            error,
            Error::Tls {
                transmission_state: TransmissionState::Unsent,
                ..
            }
        ));
    }

    struct RejectingProxy;

    impl straumr_http::ForwardProxy for RejectingProxy {
        fn authorization(&self, _: &Method, _: &str) -> Option<http::HeaderValue> {
            Some(http::HeaderValue::from_static("Basic proxy"))
        }
        fn before_write(&mut self) -> straumr_http::Result<()> {
            Ok(())
        }
        fn response(
            &mut self,
            _: straumr_http_core::Status,
            _: &[&[u8]],
        ) -> straumr_http::Result<()> {
            Err(DriverError::new(ErrorKind::ProxyAuthenticationRejected))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn forward_refusal_keeps_the_response_head() {
        let (client, mut peer) = tokio::io::duplex(2048);
        let mut transport = Transport::origin(client.compat(), Protocol::Http1);
        transport.forward = Some(Box::new(Forward(Box::new(RejectingProxy))));
        let account = account(Ok(transport));
        let server = async {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(peer.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(head.starts_with("get http://mail.test/inbox http/1.1"));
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
            .get("http://mail.test/inbox")
            .without_bearer_auth()
            .statuses_as_data([http::StatusCode::PROXY_AUTHENTICATION_REQUIRED])
            .send();
        let ((), response) = tokio::join!(server, request);
        let response = response.unwrap();
        assert_eq!(response.status.as_u16(), 407);
        assert_eq!(response.headers[header::PROXY_AUTHENTICATE], "Basic");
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
            ErrorKind::Limit
        );
    }
}
