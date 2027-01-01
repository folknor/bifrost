use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use bifrost_net::trace::{TraceExchange, TraceOutcome};
use futures::{Stream, StreamExt};
use http::Uri;
use serde::{Deserialize, Serialize};
use straumr_ws::{ClientHandshake, Message};
use tokio::sync::{mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    DataType, PushObject, PushStateChange as WebSocketStateChange,
    client::Client,
    core::{
        error::{ProblemDetails, ProblemType},
        id::{PushState, SessionState as SessionStateToken},
        request::Request,
        response::Response,
    },
};

/// Correlation survives reconnects. Keep this owner on the shared client:
/// moving it into one push stream would let a late response alias a new call
/// and would strand callers when that stream is dropped.
pub(crate) struct WsConnection {
    pub(crate) sink: tokio::sync::Mutex<Option<WsStream>>,
    pub(crate) request_id: std::sync::atomic::AtomicU64,
    pending: Arc<PendingRequests>,
}

impl WsConnection {
    pub(crate) fn new() -> Self {
        Self {
            sink: None.into(),
            request_id: std::sync::atomic::AtomicU64::new(0),
            pending: Arc::new(PendingRequests::new()),
        }
    }
}

const JMAP_WS_SUBPROTOCOL: &str = "jmap";

#[derive(Serialize)]
#[serde(bound(serialize = ""))]
struct WebSocketRequest<'a, 'client, C: crate::core::capability::Capability> {
    #[serde(rename = "@type")]
    _type: WebSocketRequestType,
    id: String,
    // Request owns the envelope schema for both HTTP and WebSocket. Flattening
    // adds only RFC 8887 metadata without a second method-call encoder.
    #[serde(flatten)]
    request: &'a Request<'client, C>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WebSocketResponse {
    /// The `id` of the request this frame answers (RFC 8887 s4.3.4),
    /// echoed by the server when the request carried one. Dropping it made
    /// two in-flight WebSocket requests indistinguishable on the read
    /// stream: `send_ws` assigned an id that nothing downstream could
    /// ever see again.
    #[serde(rename = "requestId", default)]
    request_id: Option<String>,

    /// The `methodResponses` array, kept as the raw JSON slice the frame
    /// parse already saw. It used to be a `Vec<serde_json::Value>`, which
    /// was then rebuilt into a `json!` envelope and deserialized a second
    /// time - a full `Value` tree plus a re-walk for every method response
    /// on every frame. Handing the raw slice to
    /// `Response::from_frame_parts` decodes each call result exactly once,
    /// while still leaving `sessionState` readable when the array does not
    /// decode.
    #[serde(rename = "methodResponses")]
    method_responses: Box<serde_json::value::RawValue>,

    #[serde(rename = "createdIds")]
    created_ids: Option<Box<serde_json::value::RawValue>>,

    #[serde(rename = "sessionState")]
    session_state: SessionStateToken,
}

#[derive(Debug, Serialize)]
struct WebSocketPushEnable {
    #[serde(rename = "@type")]
    _type: WebSocketPushEnableType,

    #[serde(rename = "dataTypes")]
    data_types: Option<Vec<DataType>>,

    #[serde(rename = "pushState")]
    #[serde(skip_serializing_if = "Option::is_none")]
    push_state: Option<PushState>,
}

#[derive(Debug, Serialize)]
struct WebSocketPushDisable {
    #[serde(rename = "@type")]
    _type: WebSocketPushDisableType,
}

#[derive(Debug, Serialize)]
enum WebSocketRequestType {
    Request,
}

#[derive(Debug, Serialize)]
enum WebSocketPushEnableType {
    WebSocketPushEnable,
}

#[derive(Debug, Serialize)]
enum WebSocketPushDisableType {
    WebSocketPushDisable,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WebSocketError {
    #[serde(rename = "requestId")]
    pub(crate) request_id: Option<String>,

    #[serde(rename = "type")]
    p_type: ProblemType,
    status: Option<u32>,
    title: Option<String>,
    detail: Option<String>,
    limit: Option<String>,
}

// RFC 8887 frames carry exactly one `@type` discriminator, and the
// payload fields sit beside it rather than nested under it. A nested
// `#[serde(tag = "@type")]` type (e.g. `PushObject`) would look for a
// second `@type` that the wire never sends and fail with
// `protocol.parse-failed`, so each variant's payload struct inlines the
// post-tag fields and the match arms below rebuild a `PushObject` for
// the downstream stream output.
//
// The dispatch is hand-written rather than `#[serde(tag = "@type")]`
// because an internally-tagged enum buffers the whole frame into
// serde's private `Content` tree before it picks a variant, and a
// `RawValue` field cannot survive that buffer (it comes back out as the
// newtype token, not as JSON). Keeping `methodResponses` raw is the
// whole point of this path, so the tag is read by itself first - a skim
// that allocates only the tag string and builds no value tree - and the
// chosen variant is then deserialized straight from the same bytes.
#[derive(Debug)]
enum WebSocketMessage_ {
    Response(WebSocketResponse),
    StateChange(WebSocketStateChange),
    #[cfg(feature = "calendars")]
    CalendarAlert(crate::CalendarAlert),
    RequestError(WebSocketError),
    /// An `EmailPush` or `Group` push object. Both deserialize directly as
    /// a [`PushObject`] from the frame, whose `@type` is the object's own
    /// tag. Ignoring them would drop new-mail push and every state change a
    /// server batches into a group.
    Push(PushObject),
    /// A known push message whose fields could not be decoded. The
    /// connection stays usable, but consumers must reconcile broadly because
    /// the malformed frame may have contained a state change.
    MalformedPush,
    /// A message type this build does not understand. RFC 8887 allows a
    /// client to ignore messages outside the defined response/push shapes.
    Ignored,
}

#[derive(Debug, Deserialize)]
struct FrameType {
    #[serde(rename = "@type")]
    ty: String,
}

/// Decode one RFC 8887 frame: read the `@type` discriminator, then
/// deserialize the frame's own bytes into the variant it names. Unknown
/// types are ignored for forward compatibility. A malformed push payload is
/// preserved as a soft frame error so the push lane can issue a broad
/// invalidation without killing the connection.
fn decode_frame(payload: &[u8]) -> Result<WebSocketMessage_, serde_json::Error> {
    let FrameType { ty } = serde_json::from_slice(payload)?;

    Ok(match ty.as_str() {
        "Response" => WebSocketMessage_::Response(serde_json::from_slice(payload)?),
        "StateChange" => match serde_json::from_slice(payload) {
            Ok(message) => WebSocketMessage_::StateChange(message),
            Err(_) => WebSocketMessage_::MalformedPush,
        },
        #[cfg(feature = "calendars")]
        "CalendarAlert" => match serde_json::from_slice(payload) {
            Ok(message) => WebSocketMessage_::CalendarAlert(message),
            Err(_) => WebSocketMessage_::MalformedPush,
        },
        "RequestError" => WebSocketMessage_::RequestError(serde_json::from_slice(payload)?),
        #[cfg(feature = "mail")]
        "EmailPush" => match serde_json::from_slice(payload) {
            Ok(message) => WebSocketMessage_::Push(message),
            Err(_) => WebSocketMessage_::MalformedPush,
        },
        "Group" => match serde_json::from_slice(payload) {
            Ok(message) => WebSocketMessage_::Push(message),
            Err(_) => WebSocketMessage_::MalformedPush,
        },
        _ => WebSocketMessage_::Ignored,
    })
}

#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum WebSocketMessage {
    Response {
        /// The `requestId` the server echoed, when it sent one. This is
        /// what lets a reader match a response frame to the request
        /// `send_ws` put on the wire; without it, two in-flight requests
        /// are indistinguishable.
        #[allow(dead_code)] // Raw response correlation for protocol readers.
        request_id: Option<String>,
        #[allow(dead_code)] // The Account push reader consumes notifications only.
        response: Response,
    },
    PushNotification(PushObject),
    /// An unknown message type was ignored. This lets the push reader count
    /// peer traffic without surfacing an event to account consumers.
    IgnoredFrame,
    /// A known push frame could not be decoded. The reader turns this into
    /// an unknown invalidation so no state change is lost silently.
    UnknownFrame,
    /// A control-frame pong. Surfaced rather than swallowed because it is
    /// the only evidence the push reader can get that a silent connection
    /// is still alive: JMAP defines no application-level keepalive, so a
    /// half-open socket and a quiet mailbox look identical on this stream
    /// until something answers a ping.
    Pong,
}

/// One writer at a time holds the sink lock through the flush. The driver
/// owns both halves so a failed or cancelled write retires the entire socket.
pub(crate) struct WsStream {
    writes: mpsc::Sender<WriteFrame>,
    stop: CancellationToken,
}

struct WriteFrame {
    message: Message,
    done: oneshot::Sender<Result<(), SendFailure>>,
}

#[derive(Debug)]
pub(crate) enum SendFailure {
    Unsent(straumr_ws::Error),
    InFlight(straumr_ws::Error),
}

impl std::fmt::Display for SendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsent(e) | Self::InFlight(e) => e.fmt(f),
        }
    }
}

impl WsStream {
    async fn send(&self, message: Message) -> crate::Result<()> {
        let (done, result) = oneshot::channel();
        // Cancellation releases the sink lock before the driver necessarily
        // wakes. Refuse the next sender even during that interval.
        if self.stop.is_cancelled()
            || self
                .writes
                .send(WriteFrame { message, done })
                .await
                .is_err()
        {
            return Err(crate::Error::WebSocketSend(SendFailure::Unsent(
                straumr_ws::Error::Closed,
            )));
        }
        // A cancelled push update cannot commit its local union, even if
        // the driver already flushed it. Disarm only when the caller can
        // commit in the same poll as observing a successful flush.
        let cancel = self.stop.drop_guard_ref();
        // Losing the driver after handoff can mean a partial write.
        result
            .await
            .unwrap_or(Err(SendFailure::InFlight(straumr_ws::Error::Closed)))
            .map_err(crate::Error::WebSocketSend)?;
        cancel.disarm();
        Ok(())
    }
}

/// Never park the receiver behind a slow push consumer. On overflow the
/// session reconnects from the last consumed push state, after draining the
/// queued prefix. No later checkpoint can skip the missing notification.
const FRAME_QUEUE: usize = 16;

fn drive_socket(
    mut writer: straumr_ws::tokio::SendHalf<
        bifrost_net::MeteredStream<bifrost_net::proxy::TunnelStream>,
    >,
    frames: impl Stream<Item = crate::Result<WebSocketMessage>> + Send + 'static,
) -> (
    WsStream,
    impl Stream<Item = crate::Result<WebSocketMessage>>,
) {
    let (writes, mut requests) = mpsc::channel::<WriteFrame>(1);
    let (events, mut output) = mpsc::channel(FRAME_QUEUE);
    let sink = WsStream {
        writes,
        stop: CancellationToken::new(),
    };
    let stop = sink.stop.clone();
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        let read = async move {
            let mut frames = std::pin::pin!(frames);
            while let Some(frame) = frames.next().await {
                let message = frame?;
                if let Err(error) = events.try_send(message) {
                    // Give a ready consumer a turn after a burst in one read.
                    tokio::task::yield_now().await;
                    events
                        .try_send(error.into_inner())
                        .map_err(|_| crate::Error::WebSocketClosed)?;
                }
            }
            Ok(())
        };
        let write = async move {
            while let Some(WriteFrame { message, done }) = requests.recv().await {
                // feed admits the frame atomically. After that even a Closed
                // error cannot prove that the peer saw no bytes.
                let result = async {
                    writer.feed(message).await.map_err(SendFailure::Unsent)?;
                    writer.flush().await.map_err(SendFailure::InFlight)
                }
                .await;
                let failed = result.is_err();
                if done.send(result).is_err() || failed {
                    break;
                }
            }
            Err(crate::Error::WebSocketClosed)
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(crate::Error::WebSocketClosed),
            result = write => result,
            result = read => result,
        }
    }));
    // Mark the sink closed synchronously on drop. The abort handle then
    // releases the socket, even if the stream was never polled.
    let close = sink.stop.clone().drop_guard();
    let stream = async_stream::stream! {
        let _close = close;
        while let Some(message) = output.recv().await {
            yield Ok(message);
        }
        if let Err(error) = task.await.unwrap_or(Err(crate::Error::WebSocketClosed)) {
            yield Err(error);
        }
    };
    (sink, stream)
}

/// Callers waiting for a WebSocket response, keyed by the RFC 8887
/// `requestId` their request carried.
///
/// The map is the await side of the WebSocket request door: `send_ws`
/// alone puts a frame on the wire and returns an id, which correlates
/// nothing on its own because the read stream is consumed by the push
/// reader. Registering here before the frame is written, and routing
/// matching response frames out of `frame_stream`, is what lets a caller
/// send over WebSocket and get its own answer back.
///
/// Entries are stamped with a CONNECTION GENERATION. A waiter can only
/// ever be answered by the connection it was registered on, so a
/// reconnect fails every older-generation waiter with a retryable error
/// rather than leaving it parked on a socket that no longer exists - and,
/// symmetrically, an old read stream that is drained to EOF *after* the
/// reconnect fails only its own generation and cannot reap a waiter
/// belonging to the live connection.
pub(crate) struct PendingRequests {
    inner: std::sync::Mutex<PendingInner>,
}

struct PendingInner {
    generation: u64,
    waiters: HashMap<String, Waiter>,
}

struct Waiter {
    generation: u64,
    tx: tokio::sync::oneshot::Sender<crate::Result<Response>>,
}

impl PendingRequests {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(PendingInner {
                generation: 0,
                waiters: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PendingInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Open a new connection generation: every waiter still registered
    /// belongs to a connection that is being replaced and can never be
    /// answered, so each is failed with `error()`. Returns the generation
    /// requests sent on the new connection must register under.
    pub(crate) fn begin_connection(&self, error: impl Fn() -> crate::Error) -> u64 {
        let mut inner = self.lock();
        inner.generation = inner.generation.wrapping_add(1);
        let generation = inner.generation;
        for (_, waiter) in inner.waiters.drain() {
            let _ = waiter.tx.send(Err(error()));
        }
        generation
    }

    /// Register `id` under `generation`. The returned handle deregisters
    /// on drop, so a caller that goes away before its response arrives
    /// leaves nothing behind for the reader to route to.
    pub(crate) fn register(self: &Arc<Self>, id: String, generation: u64) -> PendingResponse {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.lock()
            .waiters
            .insert(id.clone(), Waiter { generation, tx });
        PendingResponse {
            pending: Arc::clone(self),
            id,
            rx,
        }
    }

    /// Hand `outcome` to the waiter registered for `id`.
    ///
    /// Returns the outcome back when there is no such waiter - an id
    /// nobody is waiting on, or one whose caller was dropped between the
    /// lookup and the send. The reader then yields it on the stream
    /// exactly as it did before this map existed, so an unknown id
    /// wedges nothing.
    fn resolve(
        &self,
        generation: u64,
        id: &str,
        outcome: crate::Result<Response>,
    ) -> Result<(), crate::Result<Response>> {
        let mut inner = self.lock();
        if generation != inner.generation {
            return Err(outcome);
        }
        let Some(waiter) = inner.waiters.remove(id) else {
            return Err(outcome);
        };
        drop(inner);
        waiter.tx.send(outcome)
    }

    /// Fail every waiter belonging to `generation`. Used when a read
    /// stream ends: whatever that connection had not answered by then it
    /// never will.
    fn fail_generation(&self, generation: u64, error: impl Fn() -> crate::Error) {
        let mut inner = self.lock();
        let ids: Vec<String> = inner
            .waiters
            .iter()
            .filter(|(_, waiter)| waiter.generation == generation)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(waiter) = inner.waiters.remove(&id) {
                let _ = waiter.tx.send(Err(error()));
            }
        }
    }

    /// The generation new registrations belong to. Read under the
    /// client's WebSocket sink lock, which is what makes it the
    /// generation of the connection the frame is about to be written to.
    pub(crate) fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn remove(&self, id: &str) {
        self.lock().waiters.remove(id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().waiters.len()
    }
}

/// A registered wait for one WebSocket response.
///
/// Dropping it deregisters the id. That is the whole teardown story for
/// the caller side: a waiter that goes away before its frame arrives
/// leaves no entry behind, so the map cannot grow without bound on
/// cancelled or timed-out calls, and the late frame falls through to the
/// stream as an unrouted response.
pub(crate) struct PendingResponse {
    pending: Arc<PendingRequests>,
    id: String,
    rx: tokio::sync::oneshot::Receiver<crate::Result<Response>>,
}

impl PendingResponse {
    #[allow(dead_code)] // Lets protocol callers inspect the registered request id.
    pub(crate) fn request_id(&self) -> &str {
        &self.id
    }

    /// Await the correlated response.
    ///
    /// A dropped sender means the registration was torn down without an
    /// answer (the connection went away by a route that did not fail it
    /// explicitly); report it as the same retryable close the reconnect
    /// path reports rather than hanging.
    pub(crate) async fn response(mut self) -> crate::Result<Response> {
        match (&mut self.rx).await {
            Ok(outcome) => outcome,
            Err(_) => Err(crate::Error::WebSocketClosed),
        }
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        self.pending.remove(&self.id);
    }
}

const WEBSOCKET_URL_PROPERTY: &str = "urn:ietf:params:jmap:websocket url";

impl Client {
    pub(crate) async fn connect_ws(
        &self,
    ) -> crate::Result<Pin<Box<impl Stream<Item = crate::Result<WebSocketMessage>> + use<>>>> {
        let parsed = self.websocket_target()?;
        let mut trace = self.transport().websocket_net().begin_trace(
            &parsed,
            &http::Method::GET,
            &mut http::HeaderMap::new(),
        );
        let outcome = tokio::time::timeout(self.timeout, async {
            let mut retried = false;
            loop {
                let (authorization, used) = match self.transport().ws_authorization() {
                    crate::client::Authorization::Bearer(source) => {
                        let token = source.current().await.map_err(|error| {
                            crate::Error::from(crate::core::transport::TransportError::from_net(
                                error,
                            ))
                        })?;
                        // The same rule and the same error as over HTTP.
                        let value = bifrost_net::bearer_authorization(&token)
                            .map_err(crate::core::transport::TransportError::from_net)?;
                        (value, Some(token))
                    }
                    crate::client::Authorization::Basic(_) => (self.authorization().await?, None),
                };
                let result = self
                    .connect_ws_inner(&authorization, &parsed, &mut trace)
                    .await;
                if let Err(error) = &result {
                    trace.finish_attempt(upgrade_attempt_failure(error));
                }
                if !retried
                    && matches!(
                        &result,
                        Err(crate::Error::WebSocketHandshake(straumr_ws::Error::Refused(response)))
                            if response.status().as_u16() == 401
                    )
                    && let (crate::client::Authorization::Bearer(source), Some(used)) =
                        (self.transport().ws_authorization(), used)
                {
                    source.refresh_if_unchanged(used).await.map_err(|error| {
                        crate::Error::from(crate::core::transport::TransportError::from_net(error))
                    })?;
                    retried = true;
                    continue;
                }
                return result;
            }
        })
        .await;
        match outcome {
            Ok(result) => {
                trace.finish(match &result {
                    Ok(_) => TraceOutcome::Established,
                    Err(error) => TraceOutcome::Failed(upgrade_error_kind(error)),
                });
                result
            }
            Err(_) => {
                // The timeout dropped just the upgrade future. The exchange
                // still owns its pending attempt and can finish it as timed out.
                trace.finish(TraceOutcome::Failed("timeout"));
                Err(upgrade_timeout())
            }
        }
    }

    fn websocket_target(&self) -> crate::Result<url::Url> {
        let session = self.session();
        // Absent and malformed part company here. No websocket block is
        // "this server does not do websockets" - `WebSocketNotConnected`,
        // which the account layer maps to `Unsupported`. A block that is
        // present and unparseable is the server contradicting its own
        // advertisement, and reporting that as "unsupported" hides a
        // server bug behind a feature flag.
        let capabilities = match session.websocket_capability_state() {
            crate::core::session::CapabilityState::Present(capabilities) => capabilities,
            crate::core::session::CapabilityState::Absent => {
                return Err(crate::Error::WebSocketNotConnected);
            }
            crate::core::session::CapabilityState::Malformed => {
                return Err(crate::Error::MalformedCapability {
                    capability: <crate::core::capability::WebSocket as crate::core::capability::Capability>::URI,
                });
            }
        };

        // The URL is the server's, from its own capability object, so an
        // unusable one is the provider's malformed session, not the caller's.
        let url = capabilities.url().to_string();
        let uri: Uri =
            url.parse().map_err(
                |e: http::uri::InvalidUri| crate::Error::MalformedSessionUrl {
                    property: WEBSOCKET_URL_PROPERTY,
                    detail: format!("{e}: {url}"),
                },
            )?;

        if !uri.scheme_str().is_some_and(|scheme| {
            scheme.eq_ignore_ascii_case("ws") || scheme.eq_ignore_ascii_case("wss")
        }) {
            return Err(crate::Error::MalformedSessionUrl {
                property: WEBSOCKET_URL_PROPERTY,
                detail: format!("non-websocket scheme: {url}"),
            });
        }
        let parsed = url::Url::parse(&url).map_err(|error| crate::Error::MalformedSessionUrl {
            property: WEBSOCKET_URL_PROPERTY,
            detail: format!("{error}: {url}"),
        })?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(crate::Error::MalformedSessionUrl {
                property: WEBSOCKET_URL_PROPERTY,
                detail: "WebSocket URL contains userinfo or a fragment".to_string(),
            });
        }
        Ok(parsed)
    }

    async fn connect_ws_inner(
        &self,
        authorization: &http::HeaderValue,
        parsed: &url::Url,
        trace: &mut TraceExchange,
    ) -> crate::Result<Pin<Box<impl Stream<Item = crate::Result<WebSocketMessage>> + use<>>>> {
        // A fresh nonce for each attempt, including a bearer retry. Retain
        // the 64 MiB receive budget. Account keepalive owns liveness, since
        // bandwidth admission can extend a single message past 60 seconds.
        const MAX_MESSAGE: u64 = 64 * 1024 * 1024;
        let limits = straumr_ws::Limits::new()
            // Also the limit of a frame: most peers send a message as one.
            .with_max_message(MAX_MESSAGE)
            // One serialized request at a time, bounded by the session's
            // maxSizeRequest. Do not impose another 32 MiB limit here.
            .with_max_output(u64::MAX);
        let mut handshake = ClientHandshake::try_new()
            .map_err(|e| crate::Error::WebSocketHandshake(e.into()))?
            .with_limits(limits)
            .with_keepalive(
                straumr_ws::Keepalive::new().with_message_timeout(std::time::Duration::MAX),
            )
            .with_protocols(&[JMAP_WS_SUBPROTOCOL])
            .and_then(|h| {
                h.with_header(
                    "user-agent",
                    concat!("bifrost-jmap/", env!("CARGO_PKG_VERSION")).as_bytes(),
                )
            })
            .and_then(|h| h.with_header("authorization", authorization.as_bytes()))
            .map_err(crate::Error::from_invalid_header)?;

        // Derive routing, TLS identity, Host and the request target from the
        // same session URL. Only Host includes brackets and a non-default port.
        let net = self.transport().websocket_net();
        let tcp = net.connect_tunnel(parsed.as_str()).await.map_err(|e| {
            // Net says so of a connection that ended below the proxy's TLS too.
            if e.kind() == std::io::ErrorKind::TimedOut {
                upgrade_timeout()
            } else {
                // Keep the typed proxy refusal in the I/O source chain.
                crate::Error::WebSocketHandshake(e.into())
            }
        })?;
        let stream: bifrost_net::proxy::TunnelStream = if parsed.scheme() == "wss" {
            let host = &parsed[url::Position::BeforeHost..url::Position::AfterHost];
            let connector = net
                .upgrade_tls_connector()
                .map_err(crate::Error::from_tls)?;
            Box::pin(
                connector
                    .connect(host.trim_matches(['[', ']']), tcp)
                    .await
                    .map_err(|e| {
                        if e.is_timeout() {
                            upgrade_timeout()
                        } else {
                            crate::Error::from_tls(e)
                        }
                    })?,
            )
        } else {
            tcp
        };
        let stream = bifrost_net::MeteredStream::new(stream, self.transport().bandwidth_budget())
            .with_meter_sink(Some(self.transport().websocket_meter()));
        if let Some(attempt) = trace.start_attempt(parsed, &http::Method::GET, 0) {
            handshake = handshake
                .with_header("traceparent", attempt.traceparent.as_bytes())
                .map_err(crate::Error::from_invalid_header)?;
            if let Some(state) = &attempt.tracestate {
                handshake = handshake
                    .with_header("tracestate", state.as_bytes())
                    .map_err(crate::Error::from_invalid_header)?;
            }
        }
        let authority = &parsed[url::Position::BeforeHost..url::Position::AfterPort];
        let target = &parsed[url::Position::BeforePath..url::Position::AfterQuery];
        // The client's own timeout in `connect_ws` bounds the whole upgrade.
        // `connect_with` would add a fixed one that a longer setting cannot lift.
        let clock = Arc::new(straumr_ws::tokio::TokioClock::current());
        let unbounded = straumr_ws::Cutoff::after(clock, std::time::Duration::MAX);
        let result =
            straumr_ws::tokio::connect_until(stream, authority, target, &handshake, &unbounded)
                .await;
        let (stream, protocol) = match result {
            Ok(opened) => opened,
            Err(straumr_ws::Error::Response(straumr_ws::ResponseRejected::InvalidProtocol)) => {
                trace.finish_attempt(TraceOutcome::Response(
                    http::StatusCode::SWITCHING_PROTOCOLS,
                ));
                return Err(crate::Error::from_subprotocol(
                    "invalid WebSocket subprotocol",
                ));
            }
            Err(straumr_ws::Error::Io(e)) if bifrost_net::tls::is_timeout(&e) => {
                return Err(upgrade_timeout());
            }
            Err(error) => return Err(crate::Error::WebSocketHandshake(error)),
        };
        trace.finish_attempt(TraceOutcome::Response(
            http::StatusCode::SWITCHING_PROTOCOLS,
        ));
        validate_ws_subprotocol(protocol.as_deref())?;
        let (rx, tx) = stream.split();

        // Install the new sink and open the new pending-request
        // generation under the SAME lock. `send_ws` registers its waiter
        // while holding this lock too, so registration and connection
        // replacement are serialized: a waiter is only ever registered
        // against an installed connection, and every waiter of the
        // connection being replaced is failed here with a retryable
        // error instead of parking forever on a socket that is gone.
        let mut sink = self.connection.sink.lock().await;
        let generation = self
            .connection
            .pending
            .begin_connection(|| crate::Error::WebSocketClosed);

        // The read half must run the same session-divergence check the
        // HTTP door runs. A `Client` clone is an `Arc` bump and the stream
        // outlives this call, so the closure owns one.
        let client = self.clone();
        let pending = Arc::clone(&self.connection.pending);
        let frames = frame_stream(rx, pending, generation, move |session_state| {
            client.note_session_state(session_state);
        });
        let (writer, stream) = drive_socket(tx, frames);
        *sink = Some(writer);
        Ok(Box::pin(stream))
    }

    /// Put a request frame on the WebSocket and return the `requestId`
    /// it was assigned. Fire-and-forget: nothing waits for the answer.
    /// Use [`Client::send_ws_awaiting`] to get the correlated response.
    pub(crate) async fn send_ws<C: crate::core::capability::Capability>(
        &self,
        request: Request<'_, C>,
    ) -> crate::Result<String> {
        let (frame, request_id) = self.encode_ws_request(request)?;
        let mut sink = self.connection.sink.lock().await;
        sink.as_mut()
            .ok_or_else(|| crate::Error::WebSocketNotConnected)?
            .send(Message::text(frame))
            .await?;

        Ok(request_id)
    }

    /// Send a request over the WebSocket and hand back a handle that
    /// resolves to the response frame carrying the same `requestId`.
    ///
    /// The waiter is registered BEFORE the frame is written and while the
    /// sink lock is held, so a server that answers immediately cannot
    /// beat the registration, and a reconnect cannot slip between the two
    /// and leave a waiter attached to a connection that never carried the
    /// request. If the write fails, the returned handle is dropped on the
    /// error path and the registration goes with it.
    /// This request/response lane is part of RFC 8887 even though the sync
    /// account currently uses the WebSocket connection only for push.
    pub(crate) async fn send_ws_awaiting<C: crate::core::capability::Capability>(
        &self,
        request: Request<'_, C>,
    ) -> crate::Result<PendingResponse> {
        let (frame, request_id) = self.encode_ws_request(request)?;
        let mut sink = self.connection.sink.lock().await;
        let ws = sink
            .as_mut()
            .ok_or_else(|| crate::Error::WebSocketNotConnected)?;
        let pending = self
            .connection
            .pending
            .register(request_id, self.connection.pending.generation());
        ws.send(Message::text(frame)).await?;

        Ok(pending)
    }

    /// Encode one RFC 8887 `Request` frame, assigning its `requestId`
    /// and enforcing the session's `maxSizeRequest`.
    ///
    /// The size guard is on the encoded FRAME, not on the HTTP body the
    /// same calls would have produced: `maxSizeRequest` bounds the
    /// request the server receives, and over WebSocket that request is
    /// the frame, envelope and `requestId` included.
    fn encode_ws_request<C: crate::core::capability::Capability>(
        &self,
        request: Request<'_, C>,
    ) -> crate::Result<(String, String)> {
        // Assign a request id. The counter is the CLIENT's, so ids do not
        // repeat across reconnects: a per-connection counter restarted at
        // 0, and a late response from the old connection then carried an
        // id the new one was about to reuse.
        let max_size_request = request
            .session_state()
            .session()
            .core_limits()
            .max_size_request();
        let request_id = self.next_ws_request_id();

        let frame = serde_json::to_string(&WebSocketRequest {
            _type: WebSocketRequestType::Request,
            id: request_id.clone(),
            request: &request,
        })
        .map_err(crate::Error::RequestEncode)?;

        // Read the same cached bound as HTTP, from the request's snapshot.
        if let Some(max) = max_size_request
            && frame.len() > max
        {
            return Err(crate::Error::RequestSizeLimit {
                max,
                size: frame.len(),
            });
        }

        Ok((frame, request_id))
    }

    pub(crate) async fn enable_push_ws(
        &self,
        data_types: Option<impl IntoIterator<Item = DataType>>,
        push_state: Option<impl Into<PushState>>,
    ) -> crate::Result<()> {
        let frame = serde_json::to_string(&WebSocketPushEnable {
            _type: WebSocketPushEnableType::WebSocketPushEnable,
            data_types: data_types.map(|it| it.into_iter().collect()),
            push_state: push_state.map(std::convert::Into::into),
        })
        .map_err(crate::Error::RequestEncode)?;
        self.connection
            .sink
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| crate::Error::WebSocketNotConnected)?
            .send(Message::text(frame))
            .await
    }

    pub(crate) async fn disable_push_ws(&self) -> crate::Result<()> {
        let frame = serde_json::to_string(&WebSocketPushDisable {
            _type: WebSocketPushDisableType::WebSocketPushDisable,
        })
        .map_err(crate::Error::RequestEncode)?;
        self.connection
            .sink
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| crate::Error::WebSocketNotConnected)?
            .send(Message::text(frame))
            .await
    }

    pub(crate) async fn ws_ping(&self) -> crate::Result<()> {
        self.connection
            .sink
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| crate::Error::WebSocketNotConnected)?
            .send(Message::Ping(Default::default()))
            .await
    }
}

/// Frame-level decoding of an established JMAP WebSocket read half.
///
/// Split out from `connect_ws` so the close / error / binary arms can be
/// driven from an in-memory stream of `Message`s without a socket: the
/// transport half is the only part of `connect_ws` that needs a real
/// connection.
/// `on_session_state` receives every response frame's `sessionState`, so
/// the WebSocket door detects session divergence exactly as the HTTP door
/// does. It is a callback rather than a `Client` handle so this function
/// stays drivable from an in-memory frame transcript.
///
/// `pending` is the correlation map: a `Response` or `RequestError` frame
/// whose `requestId` a caller is waiting on is routed to that caller and
/// NOT yielded, since the outcome belongs to whoever asked for it. Every
/// other frame - all push traffic, pongs, and any response for an id
/// nobody is waiting on - is yielded exactly as before, so the push
/// reader is unaffected. When the stream ends, waiters of `generation`
/// are failed: this connection will answer nothing further.
fn frame_stream<S, F>(
    mut rx: S,
    pending: Arc<PendingRequests>,
    generation: u64,
    mut on_session_state: F,
) -> impl Stream<Item = crate::Result<WebSocketMessage>> + use<S, F>
where
    S: Stream<Item = Result<Message, straumr_ws::Error>> + Unpin,
    F: FnMut(&str),
{
    // A writer failure, overflow or drop can cancel the reader even before
    // its first poll. Fail the waiters on all those paths as well as EOF.
    struct Generation(Arc<PendingRequests>, u64);
    impl Drop for Generation {
        fn drop(&mut self) {
            self.0
                .fail_generation(self.1, || crate::Error::WebSocketClosed);
        }
    }
    let guard = Generation(Arc::clone(&pending), generation);
    async_stream::stream! {
        let mut saw_close = false;
        let mut invalid_data = false;

        while let Some(message) = rx.next().await {
            match message {
                Ok(Message::Text(payload)) => {
                    match decode_frame(payload.as_bytes()) {
                        Ok(message) => match message {
                            WebSocketMessage_::Response(response) => {
                                // Session divergence is checked on the frame's own
                                // `sessionState`, before the method responses are
                                // touched: a frame whose
                                // method responses fail to decode still carried a
                                // truthful session state, and dropping that would
                                // leave the client running on a session the server
                                // has already replaced.
                                on_session_state(&response.session_state);
                                let request_id = response.request_id;
                                // Decode the method responses in place, from
                                // the raw slice the frame parse already
                                // captured: one pass, no intermediate
                                // `serde_json::Value` envelope.
                                let outcome = Response::from_frame_parts(
                                    &response.method_responses,
                                    response
                                        .created_ids
                                        .map(crate::core::response::CreatedIds::new),
                                    response.session_state,
                                )
                                .map_err(crate::Error::EnvelopeDecode);
                                // Route to the caller waiting on this id, if
                                // any. A decode failure goes to the waiter too:
                                // the frame WAS its answer, and yielding the
                                // error onto the push stream instead would leave
                                // that caller parked until the connection died.
                                // If nobody owns a malformed response, closing
                                // the connection below makes it a transient
                                // reconnect instead of a terminal push error.
                                // Malformed means not an array of call
                                // triples: an unreadable `error` BODY stays
                                // with its own call and the frame is yielded,
                                // since reconnecting would fail every other
                                // waiter on a socket that is still readable.
                                let unrouted = match request_id.as_deref() {
                                    Some(id) => pending.resolve(generation, id, outcome).err(),
                                    None => Some(outcome),
                                };
                                if let Some(outcome) = unrouted {
                                    match outcome {
                                        Ok(response) => yield Ok(WebSocketMessage::Response {
                                            request_id,
                                            response,
                                        }),
                                        Err(crate::Error::EnvelopeDecode(_)) => {
                                            invalid_data = true;
                                            break;
                                        }
                                        Err(e) => yield Err(e),
                                    }
                                }
                            }
                            WebSocketMessage_::StateChange(WebSocketStateChange { changed, push_state }) => {
                                yield Ok(WebSocketMessage::PushNotification(PushObject::StateChange { changed, push_state }))
                            }
                            #[cfg(feature = "calendars")]
                            WebSocketMessage_::CalendarAlert(alert) => {
                                yield Ok(WebSocketMessage::PushNotification(PushObject::CalendarAlert(alert)))
                            }
                            WebSocketMessage_::Push(push) => {
                                yield Ok(WebSocketMessage::PushNotification(push))
                            }
                            WebSocketMessage_::RequestError(err) => {
                                // A request-level error naming a requestId is
                                // that request's answer, so it fails the waiter
                                // rather than riding the push stream. An error
                                // with no id - notably the asynchronous
                                // rejection of a push-enable frame, which
                                // carries no id - is yielded exactly as before,
                                // which is what ends the push session
                                // `Failed`.
                                let request_id = err.request_id.clone();
                                let error: crate::Error = ProblemDetails::from(err).into();
                                let unrouted = match request_id.as_deref() {
                                    Some(id) => pending.resolve(generation, id, Err(error)).err(),
                                    None => Some(Err(error)),
                                };
                                if let Some(Err(error)) = unrouted {
                                    yield Err(error);
                                }
                            }
                            WebSocketMessage_::MalformedPush => {
                                yield Ok(WebSocketMessage::UnknownFrame);
                            }
                            WebSocketMessage_::Ignored => {
                                yield Ok(WebSocketMessage::IgnoredFrame);
                            }
                        },
                        Err(_) => {
                            invalid_data = true;
                            break;
                        }
                    }
                }
                Ok(Message::Binary(_)) => {
                    invalid_data = true;
                    break;
                }
                Ok(Message::Close(_)) => {
                    saw_close = true;
                }
                Ok(Message::Pong(_)) => {
                    yield Ok(WebSocketMessage::Pong);
                }
                Ok(_) => (),
                // Post-handshake runtime drop. Classification is
                // `Protocol(PartialResponse) + Attempt(Acknowledged)`.
                // The socket driver ends the session on the first error.
                Err(err) => yield Err(crate::Error::WebSocketRuntime(err)),
            }
        }

        // The connection is finished, so nothing it was asked will ever
        // be answered. Fail this generation's waiters with the retryable
        // close rather than leaving them parked. Only this generation:
        // an old stream drained to EOF after a reconnect must not reap a
        // waiter belonging to the live connection.
        drop(guard);

        if saw_close || invalid_data {
            yield Err(crate::Error::WebSocketClosed);
        }
    }
}

fn upgrade_timeout() -> crate::Error {
    crate::core::transport::TransportError::from_net(bifrost_net::Error::Timeout {
        transmission_state: bifrost_net::TransmissionState::Unsent,
    })
    .into()
}

fn upgrade_attempt_failure(error: &crate::Error) -> TraceOutcome {
    if let crate::Error::WebSocketHandshake(straumr_ws::Error::Refused(response)) = error
        && let Ok(status) = http::StatusCode::from_u16(response.status().as_u16())
    {
        return TraceOutcome::Response(status);
    }
    TraceOutcome::Failed(upgrade_error_kind(error))
}

fn upgrade_error_kind(error: &crate::Error) -> &'static str {
    match error {
        crate::Error::Transport(error) => error
            .net()
            .map_or("transport", bifrost_net::Error::kind_name),
        crate::Error::WebSocketSetup(crate::WebSocketSetupError::Subprotocol(_)) => {
            "websocket_subprotocol"
        }
        crate::Error::WebSocketSetup(crate::WebSocketSetupError::InvalidHeader(_)) => {
            "invalid_header"
        }
        crate::Error::WebSocketSetup(crate::WebSocketSetupError::Tls(_)) => "tls",
        crate::Error::WebSocketHandshake(_) => "websocket_handshake",
        _ => "websocket_upgrade",
    }
}

fn validate_ws_subprotocol(protocol: Option<&str>) -> crate::Result<()> {
    if protocol == Some(JMAP_WS_SUBPROTOCOL) {
        Ok(())
    } else {
        Err(crate::Error::from_subprotocol(
            "server did not accept the jmap WebSocket subprotocol",
        ))
    }
}

impl From<WebSocketError> for ProblemDetails {
    fn from(problem: WebSocketError) -> Self {
        ProblemDetails::new(
            problem.p_type,
            problem.status,
            problem.title,
            problem.detail,
            problem.limit,
            problem.request_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_jmap_subprotocol() {
        validate_ws_subprotocol(Some("jmap")).unwrap();
    }

    #[test]
    fn rejects_missing_subprotocol() {
        let err = validate_ws_subprotocol(None).unwrap_err();

        assert!(matches!(
            err,
            crate::Error::WebSocketSetup(crate::WebSocketSetupError::Subprotocol(_))
        ));
    }

    #[test]
    fn rejects_wrong_subprotocol() {
        let err = validate_ws_subprotocol(Some("other")).unwrap_err();

        assert!(matches!(
            err,
            crate::Error::WebSocketSetup(crate::WebSocketSetupError::Subprotocol(_))
        ));
    }

    // A real RFC 8887 StateChange frame carries exactly one `@type`.
    // The frame dispatch consumes it, so the variant's payload struct
    // must inline `changed` directly; a nested `#[serde(tag = "@type")]`
    // payload would demand a second `@type` the wire never sends.
    #[test]
    fn deserializes_single_type_state_change_frame() {
        let frame = r#"{"@type":"StateChange","changed":{"u1138":{"Mailbox":"f9a8d3"}},"pushState":"ps-9"}"#;

        let message = decode_frame(frame.as_bytes()).unwrap();

        let WebSocketMessage_::StateChange(WebSocketStateChange {
            changed,
            push_state,
        }) = message
        else {
            panic!("expected StateChange variant, got {message:?}");
        };

        let by_type = changed.get("u1138").expect("account entry present");
        assert_eq!(by_type.len(), 1);
        assert_eq!(by_type.values().next().map(String::as_str), Some("f9a8d3"));
        assert_eq!(push_state.as_deref(), Some("ps-9"));
    }

    /// Stub read half of a JMAP WebSocket: a canned transcript replayed in
    /// order, no socket. WebSocket frames do not cross the HTTP dispatch a
    /// scripted net replaces, so this lane keeps a stub of its own.
    struct StubWsTransport {
        frames: Vec<Result<Message, straumr_ws::Error>>,
    }

    impl StubWsTransport {
        fn new(frames: Vec<Result<Message, straumr_ws::Error>>) -> Self {
            Self { frames }
        }

        fn open_ws(self) -> impl Stream<Item = Result<Message, straumr_ws::Error>> + Unpin {
            futures::stream::iter(self.frames)
        }
    }

    fn io_error() -> straumr_ws::Error {
        std::io::Error::other("peer reset").into()
    }

    async fn decode(
        frames: Vec<Result<Message, straumr_ws::Error>>,
    ) -> Vec<crate::Result<WebSocketMessage>> {
        decode_observing(frames, |_| {}).await
    }

    /// `decode`, with the session states the frames reported handed to
    /// `observe` in arrival order.
    async fn decode_observing(
        frames: Vec<Result<Message, straumr_ws::Error>>,
        observe: impl FnMut(&str),
    ) -> Vec<crate::Result<WebSocketMessage>> {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        frame_stream(
            StubWsTransport::new(frames).open_ws(),
            pending,
            generation,
            observe,
        )
        .collect::<Vec<_>>()
        .await
    }

    /// `decode`, against a caller-supplied pending map so a test can
    /// register waiters and see which frames the reader routes to them.
    fn decode_with_pending(
        frames: Vec<Result<Message, straumr_ws::Error>>,
        pending: &Arc<PendingRequests>,
        generation: u64,
    ) -> impl std::future::Future<Output = Vec<crate::Result<WebSocketMessage>>> + use<> {
        let stream = frame_stream(
            StubWsTransport::new(frames).open_ws(),
            Arc::clone(pending),
            generation,
            |_| {},
        );
        async move { stream.collect::<Vec<_>>().await }
    }

    fn response_frame(id: Option<&str>, session_state: &str) -> Message {
        let id = id.map_or(String::new(), |id| format!(r#""requestId":"{id}","#));
        Message::text(format!(
            r#"{{"@type":"Response",{id}"methodResponses":[["Core/echo",{{}},"c0"]],"sessionState":"{session_state}"}}"#
        ))
    }

    #[tokio::test]
    async fn unknown_frame_type_is_ignored_and_later_push_is_decoded() {
        let out = decode(vec![
            Ok(Message::text(
                r#"{"@type":"FutureExtension","value":1}"#.to_string(),
            )),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Ok(WebSocketMessage::IgnoredFrame)));
        assert!(matches!(
            out[1],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
    }

    #[cfg(not(feature = "calendars"))]
    #[tokio::test]
    async fn calendar_alert_frame_is_ignored_when_calendars_are_disabled() {
        let out = decode(vec![
            Ok(Message::text(r#"{"@type":"CalendarAlert"}"#.to_string())),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Ok(WebSocketMessage::IgnoredFrame)));
        assert!(matches!(
            out[1],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn malformed_push_frame_requests_reconcile_without_ending_the_stream() {
        let out = decode(vec![
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":"invalid"}"#.to_string(),
            )),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Ok(WebSocketMessage::UnknownFrame)));
        assert!(matches!(
            out[1],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn binary_frame_ends_the_connection_as_a_retryable_close() {
        let out = decode(vec![
            Ok(Message::Binary(vec![0, 1])),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(crate::Error::WebSocketClosed)));
    }

    #[tokio::test]
    async fn close_frame_yields_closed_only_after_the_stream_ends() {
        let out = decode(vec![
            Ok(Message::Close(None)),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        // The close arm only records; frames queued behind it are still
        // decoded, and `WebSocketClosed` is emitted last.
        assert_eq!(out.len(), 2);
        assert!(matches!(
            out[0],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
        assert!(matches!(out[1], Err(crate::Error::WebSocketClosed)));
    }

    #[tokio::test]
    async fn stream_end_without_close_frame_is_silent() {
        let out = decode(vec![Ok(Message::Ping(Default::default()))]).await;

        // Ping / pong fall through the `Ok(_)` arm, and an EOF that was
        // not preceded by a close frame yields nothing at all.
        assert!(out.is_empty(), "expected no items, got {out:?}");
    }

    #[tokio::test]
    async fn runtime_error_is_yielded_and_the_stream_keeps_reading() {
        let out = decode(vec![
            Err(io_error()),
            Ok(Message::text(
                r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
            )),
        ])
        .await;

        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Err(crate::Error::WebSocketRuntime(_))));
        assert!(matches!(
            out[1],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn malformed_text_frame_ends_the_connection_as_a_retryable_close() {
        let out = decode(vec![Ok(Message::text("not json".to_string()))]).await;

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(crate::Error::WebSocketClosed)));
    }

    #[tokio::test]
    async fn request_error_frame_becomes_problem_details() {
        let frame = r#"{"@type":"RequestError","requestId":"7","type":"urn:ietf:params:jmap:error:limit","status":400,"limit":"maxSizeRequest"}"#;

        let out = decode(vec![Ok(Message::text(frame.to_string()))]).await;

        assert_eq!(out.len(), 1);
        let Err(crate::Error::Problem { details, transport }) = &out[0] else {
            panic!("expected Problem, got {:?}", out[0]);
        };
        assert!(transport.is_none());
        assert_eq!(details.status(), Some(400));
        assert_eq!(details.limit(), Some("maxSizeRequest"));
        assert_eq!(details.request_id(), Some("7"));
    }

    /// A `Response` frame decodes into a `Response` in one pass: the
    /// envelope fields it carries beside `@type`/`requestId` are read
    /// straight off the frame, and the `methodResponses` array goes to
    /// `Response::from_frame_parts` as the raw slice the frame parse
    /// already captured.
    #[tokio::test]
    async fn response_frame_decodes_into_a_response() {
        let frame = r#"{"@type":"Response","methodResponses":[["Core/echo",{"hello":true},"c0"]],"createdIds":{"k":"v"},"sessionState":"s-1"}"#;

        let out = decode(vec![Ok(Message::text(frame.to_string()))]).await;

        assert_eq!(out.len(), 1);
        let Ok(WebSocketMessage::Response { response, .. }) = &out[0] else {
            panic!("expected Response, got {:?}", out[0]);
        };
        assert_eq!(response.session_state(), "s-1");
        assert_eq!(
            response.created_id("k"),
            crate::core::response::CreatedId::Named("v".to_string())
        );
    }

    /// RFC 8887 s4.3.4 echoes `requestId` so a client can match a
    /// `Response` frame to the request it answers. Dropping it made two
    /// in-flight WebSocket requests indistinguishable on the read stream,
    /// while `send_ws` went on assigning ids nothing could ever use.
    #[tokio::test]
    async fn a_response_frame_carries_the_request_id_it_answers() {
        let frame = |id: &str| {
            Ok(Message::text(format!(
                r#"{{"@type":"Response","requestId":"{id}","methodResponses":[["Core/echo",{{}},"c0"]],"sessionState":"s-1"}}"#
            )))
        };
        let out = decode(vec![
            frame("7"),
            frame("8"),
            // A server that echoes no id is still decodable; the absence
            // is reported as absence, not as some other request's id.
            Ok(Message::text(
                r#"{"@type":"Response","methodResponses":[["Core/echo",{},"c0"]],"sessionState":"s-1"}"#
                    .to_string(),
            )),
        ])
        .await;

        let ids = out
            .iter()
            .map(|message| match message {
                Ok(WebSocketMessage::Response { request_id, .. }) => request_id.clone(),
                other => panic!("expected Response, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![Some("7".to_string()), Some("8".to_string()), None]
        );
    }

    /// `Client::send_request` compares every response's `sessionState`
    /// against the session it is running on - the mechanism the whole
    /// scope-lifecycle `CapabilityChanged` story rests on. The WebSocket
    /// door skipped that comparison entirely, handing every response frame
    /// up without ever reading its `sessionState`, so staleness went
    /// undetected on the connection that stays open longest - the one
    /// most likely to outlive a session change. It must observe the
    /// state on every response frame,
    /// including one whose method responses do not decode: that frame's
    /// session state was still truthful.
    #[tokio::test]
    async fn every_response_frame_reports_its_session_state() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&seen);
        let out = decode_observing(
            vec![
                Ok(Message::text(
                    r#"{"@type":"Response","methodResponses":[["Core/echo",{},"c0"]],"sessionState":"s-1"}"#.to_string(),
                )),
                // Undecodable method responses, truthful session state.
                Ok(Message::text(
                    r#"{"@type":"Response","methodResponses":[[1,2]],"sessionState":"s-2"}"#
                        .to_string(),
                )),
                // The malformed unclaimed response closes the connection, so
                // this later push frame is not read.
                Ok(Message::text(
                    r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
                )),
            ],
            move |state| recorder.lock().expect("seen").push(state.to_string()),
        )
        .await;

        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Ok(WebSocketMessage::Response { .. })));
        assert!(matches!(out[1], Err(crate::Error::WebSocketClosed)));
        assert_eq!(
            *seen.lock().expect("seen"),
            vec!["s-1".to_string(), "s-2".to_string()]
        );
    }

    #[tokio::test]
    async fn unclaimed_response_decode_failure_reconnects_the_connection() {
        // The outer frame parses (methodResponses is a JSON array), but
        // its entries are not call triples. With no matching requestId to
        // deliver the error to, the reader closes this connection so push
        // reconnects rather than treating the bad response as terminal.
        let frame = r#"{"@type":"Response","methodResponses":[[1,2]],"sessionState":"s-1"}"#;

        let out = decode(vec![Ok(Message::text(frame.to_string()))]).await;

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(crate::Error::WebSocketClosed)));
    }

    /// The point of the correlation map: a caller can send over the
    /// WebSocket and get back ITS answer. Two waiters must be told apart
    /// on one read stream, whatever order the server answers in, and a
    /// routed frame must not also ride the push stream - the outcome
    /// belongs to the caller that asked for it.
    #[tokio::test]
    async fn two_in_flight_requests_are_told_apart_on_the_read_stream() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let seven = pending.register("7".to_string(), generation);
        let eight = pending.register("8".to_string(), generation);

        // Answered out of order, which is exactly the case an id-less
        // reader cannot survive.
        let out = decode_with_pending(
            vec![
                Ok(response_frame(Some("8"), "s-8")),
                Ok(response_frame(Some("7"), "s-7")),
            ],
            &pending,
            generation,
        )
        .await;

        assert!(out.is_empty(), "routed frames must not be yielded: {out:?}");
        assert_eq!(
            seven
                .response()
                .await
                .expect("waiter 7 answered")
                .session_state(),
            "s-7"
        );
        assert_eq!(
            eight
                .response()
                .await
                .expect("waiter 8 answered")
                .session_state(),
            "s-8"
        );
        assert_eq!(pending.len(), 0, "answered waiters must be deregistered");
    }

    /// A response for an id nobody is waiting on - a late frame from a
    /// cancelled call, or a server echoing something we never sent -
    /// must not wedge the reader. It falls through to the stream exactly
    /// as it did before the map existed.
    #[tokio::test]
    async fn a_response_for_an_unknown_id_still_reaches_the_stream() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);

        let out = decode_with_pending(
            vec![
                Ok(response_frame(Some("999"), "s-unknown")),
                Ok(response_frame(Some("7"), "s-7")),
            ],
            &pending,
            generation,
        )
        .await;

        assert_eq!(out.len(), 1, "only the unrouted frame is yielded: {out:?}");
        let Ok(WebSocketMessage::Response {
            request_id,
            response,
        }) = &out[0]
        else {
            panic!("expected Response, got {:?}", out[0]);
        };
        assert_eq!(request_id.as_deref(), Some("999"));
        assert_eq!(response.session_state(), "s-unknown");
        // The frame the reader could not route did not stop it routing
        // the one it could.
        assert_eq!(
            waiter
                .response()
                .await
                .expect("waiter answered")
                .session_state(),
            "s-7"
        );
    }

    /// Teardown on the caller side: a waiter dropped before its response
    /// must leave no entry behind, or the map grows without bound on
    /// every cancelled or timed-out call. The late frame then falls
    /// through to the stream like any unknown id.
    #[tokio::test]
    async fn a_dropped_waiter_leaves_no_registration_behind() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);
        assert_eq!(pending.len(), 1);
        drop(waiter);
        assert_eq!(pending.len(), 0, "a dropped waiter must deregister");

        let out = decode_with_pending(
            vec![Ok(response_frame(Some("7"), "s-7"))],
            &pending,
            generation,
        )
        .await;

        assert_eq!(out.len(), 1, "the orphaned frame is yielded: {out:?}");
        assert!(matches!(out[0], Ok(WebSocketMessage::Response { .. })));
    }

    /// A reconnect must fail every waiter of the connection it replaces,
    /// with a retryable error, rather than leaving them parked on a
    /// socket that is gone. `WebSocketClosed` classifies as
    /// `Protocol(PartialResponse)` -> `Retry(SameRequest)`.
    #[tokio::test]
    async fn a_reconnect_fails_every_pending_waiter() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let seven = pending.register("7".to_string(), generation);
        let eight = pending.register("8".to_string(), generation);

        let next = pending.begin_connection(|| crate::Error::WebSocketClosed);

        assert_ne!(next, generation, "a reconnect opens a new generation");
        assert_eq!(pending.len(), 0);
        for waiter in [seven, eight] {
            let id = waiter.request_id().to_string();
            let err = waiter
                .response()
                .await
                .expect_err("a reconnect must fail the waiter");
            assert!(
                matches!(err, crate::Error::WebSocketClosed),
                "waiter {id} got {err:?}"
            );
        }
    }

    /// The other half of the reconnect race: an OLD read stream drained
    /// to EOF after the reconnect must fail only its own generation.
    /// Failing indiscriminately would reap the waiter belonging to the
    /// live connection - the same leak moved one layer over.
    #[tokio::test]
    async fn an_ended_stream_fails_only_its_own_generation() {
        let pending = Arc::new(PendingRequests::new());
        let old_generation = pending.generation();
        let stale = pending.register("7".to_string(), old_generation);

        // Reconnect: the stale waiter is failed here, and a fresh
        // request is sent on the new connection.
        let new_generation = pending.begin_connection(|| crate::Error::WebSocketClosed);
        let live = pending.register("8".to_string(), new_generation);

        // Even a frame naming the live id cannot answer across connections.
        let out = decode_with_pending(
            vec![Ok(response_frame(Some("8"), "stale"))],
            &pending,
            old_generation,
        )
        .await;
        assert!(matches!(
            out.as_slice(),
            [Ok(WebSocketMessage::Response { .. })]
        ));

        assert!(matches!(
            stale.response().await.expect_err("stale waiter failed"),
            crate::Error::WebSocketClosed
        ));
        assert_eq!(
            pending.len(),
            1,
            "the live connection's waiter must survive the old stream ending"
        );

        // And the live connection still answers it.
        let out = decode_with_pending(
            vec![Ok(response_frame(Some("8"), "s-8"))],
            &pending,
            new_generation,
        )
        .await;
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(
            live.response()
                .await
                .expect("live waiter answered")
                .session_state(),
            "s-8"
        );
    }

    /// A stream that ends while a waiter of its own generation is still
    /// registered fails it: that connection will answer nothing further,
    /// and hanging is the one outcome with no recovery.
    #[tokio::test]
    async fn an_ended_stream_fails_its_own_pending_waiters() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);

        let out = decode_with_pending(vec![Ok(Message::Close(None))], &pending, generation).await;

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Err(crate::Error::WebSocketClosed)));
        assert!(matches!(
            waiter.response().await.expect_err("waiter failed"),
            crate::Error::WebSocketClosed
        ));
    }

    /// A `RequestError` naming a `requestId` IS that request's answer.
    /// It must fail the waiter rather than ride the push stream, where
    /// the caller would never see it. One carrying no id - notably the
    /// asynchronous rejection of a push-enable frame, which has no id -
    /// still reaches the stream, which is what ends the push session
    /// `Failed`.
    #[tokio::test]
    async fn a_request_error_fails_the_waiter_it_names() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);

        let out = decode_with_pending(
            vec![
                Ok(Message::text(
                    r#"{"@type":"RequestError","requestId":"7","type":"urn:ietf:params:jmap:error:limit","status":400,"limit":"maxSizeRequest"}"#.to_string(),
                )),
                Ok(Message::text(
                    r#"{"@type":"RequestError","type":"urn:ietf:params:jmap:error:unknownCapability","status":400}"#.to_string(),
                )),
            ],
            &pending,
            generation,
        )
        .await;

        assert_eq!(out.len(), 1, "only the id-less error is yielded: {out:?}");
        let Err(crate::Error::Problem { details, .. }) = &out[0] else {
            panic!("expected Problem, got {:?}", out[0]);
        };
        assert_eq!(details.request_id(), None);

        let Err(crate::Error::Problem { details, .. }) = waiter.response().await else {
            panic!("the named waiter must receive its own error");
        };
        assert_eq!(details.limit(), Some("maxSizeRequest"));
    }

    /// A response frame whose method responses do not decode was still
    /// that request's answer. The error goes to the waiter; yielding it
    /// on the push stream instead would leave the caller parked until
    /// the connection died.
    #[tokio::test]
    async fn an_undecodable_response_frame_fails_its_waiter() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);

        let out = decode_with_pending(
            vec![Ok(Message::text(
                r#"{"@type":"Response","requestId":"7","methodResponses":[[1,2]],"sessionState":"s-1"}"#
                    .to_string(),
            ))],
            &pending,
            generation,
        )
        .await;

        assert!(
            out.is_empty(),
            "routed to the waiter, not the stream: {out:?}"
        );
        assert!(matches!(
            waiter.response().await.expect_err("waiter failed"),
            crate::Error::EnvelopeDecode(_)
        ));
    }

    /// Push traffic is untouched by the correlation map: a `StateChange`
    /// frame arriving while a request is in flight is still yielded, and
    /// the waiter is still waiting afterwards.
    #[tokio::test]
    async fn push_frames_are_unaffected_by_a_pending_request() {
        let pending = Arc::new(PendingRequests::new());
        let generation = pending.generation();
        let waiter = pending.register("7".to_string(), generation);

        let out = decode_with_pending(
            vec![
                Ok(Message::text(
                    r#"{"@type":"StateChange","changed":{"u1":{"Mailbox":"s1"}}}"#.to_string(),
                )),
                Ok(response_frame(Some("7"), "s-7")),
                Ok(Message::Ping(Default::default())),
            ],
            &pending,
            generation,
        )
        .await;

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(
            out[0],
            Ok(WebSocketMessage::PushNotification(
                PushObject::StateChange { .. }
            ))
        ));
        assert_eq!(
            waiter
                .response()
                .await
                .expect("waiter answered")
                .session_state(),
            "s-7"
        );
    }

    /// `maxSizeRequest` (RFC 8620 s2) is a hard limit the server rejects
    /// the whole request over. The HTTP door refuses to send an oversized
    /// batch; the WebSocket door had no guard at all, so an oversized
    /// frame went out and came back as an opaque request-level problem.
    /// Enforced on the encoded FRAME, since over WebSocket the frame is
    /// the request.
    #[cfg(feature = "mail")]
    #[test]
    fn an_oversized_websocket_frame_is_refused_before_the_wire() {
        let client = size_limited_client(400);
        let account = client
            .primary_account::<crate::core::capability::Mail>()
            .unwrap();
        let mut request = account.build();
        request
            .call(crate::mailbox::MailboxGet::new())
            .expect("call is added");
        let big = client.build_oversized_request();

        // A small request still encodes.
        let (frame, _) = client
            .encode_ws_request(request)
            .expect("a request within the limit encodes");
        assert!(frame.len() <= 400, "fixture must fit: {}", frame.len());

        let err = client
            .encode_ws_request(big)
            .expect_err("an oversized frame must not reach the wire");
        let crate::Error::RequestSizeLimit { max, size } = err else {
            panic!("expected RequestSizeLimit, got {err:?}");
        };
        assert_eq!(max, 400);
        assert!(size > 400, "reported size {size} must exceed the limit");
    }

    /// An unadvertised or zero `maxSizeRequest` is not enforced, for the
    /// same reason cached positive bounds decline unusable advertisements:
    /// session validation is the gate for both, and enforcing a zero here
    /// would fail every request as a client bug.
    #[cfg(feature = "mail")]
    #[test]
    fn a_zero_max_size_request_is_not_enforced() {
        let client = size_limited_client(0);
        let big = client.build_oversized_request();

        client
            .encode_ws_request(big)
            .expect("a zero limit is not a bound this door enforces");
    }

    #[cfg(feature = "mail")]
    #[test]
    fn websocket_encoding_uses_the_requests_session_limit() {
        let original = size_limited_client(10000);
        let encoder = size_limited_client(1);
        let request = original.build_oversized_request();
        encoder
            .encode_ws_request(request)
            .expect("the encoder must retain the request's original limit");

        let original = size_limited_client(1);
        let encoder = size_limited_client(10000);
        let request = original.build_oversized_request();
        assert!(matches!(
            encoder.encode_ws_request(request),
            Err(crate::Error::RequestSizeLimit { max: 1, .. })
        ));
    }

    #[cfg(feature = "mail")]
    #[test]
    fn websocket_frame_wraps_the_http_request_envelope() {
        let client = size_limited_client(10000);
        let request = client.build_oversized_request();
        let http = serde_json::to_value(&request).unwrap();
        let (frame, id) = client.encode_ws_request(request).unwrap();
        let mut frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
        let object = frame.as_object_mut().unwrap();
        assert_eq!(object.remove("@type"), Some(serde_json::json!("Request")));
        assert_eq!(object.remove("id"), Some(serde_json::json!(id)));
        assert_eq!(frame, http);
    }

    #[cfg(feature = "mail")]
    fn size_limited_client(max_size_request: usize) -> Client {
        let session: crate::core::session::Session = serde_json::from_value(serde_json::json!({
            "capabilities": {
                "urn:ietf:params:jmap:core": {
                    "maxSizeUpload": 1000,
                    "maxConcurrentUpload": 2,
                    "maxSizeRequest": max_size_request,
                    "maxConcurrentRequests": 4,
                    "maxCallsInRequest": 64,
                    "maxObjectsInGet": 256,
                    "maxObjectsInSet": 100,
                    "collationAlgorithms": []
                },
                "urn:ietf:params:jmap:mail": {}
            },
            "accounts": {},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "A1"},
            "username": "user@example.test",
            "apiUrl": "https://jmap.invalid/api",
            "downloadUrl": "https://jmap.invalid/dl/{accountId}/{blobId}/{name}/{type}",
            "uploadUrl": "https://jmap.invalid/upload/{accountId}",
            "eventSourceUrl": "https://jmap.invalid/es",
            "state": "session-1"
        }))
        .expect("session fixture parses");
        let transport = crate::http_transport::HttpTransport::new(
            http::header::HeaderMap::new(),
            crate::client::Authorization::Basic(http::HeaderValue::from_static("Basic dTpw")),
            bifrost_net::AccountId("jmap-ws-size".to_string()),
            std::time::Duration::from_secs(5),
            false,
            Arc::new(std::collections::HashSet::new()),
        )
        .expect("transport builds");
        Client::with_transport(transport, session, "https://jmap.invalid/session")
            .expect("client builds")
    }

    #[cfg(feature = "mail")]
    impl Client {
        /// A request whose encoded frame comfortably exceeds a 400-byte
        /// limit, built from ordinary method calls.
        fn build_oversized_request(&self) -> Request<'_, crate::core::capability::Mail> {
            let mut request = Request::test_scoped(self, "A1");
            for _ in 0..16 {
                request
                    .call(
                        crate::mailbox::MailboxGet::new()
                            .ids(["a-fairly-long-mailbox-id-value".to_string()]),
                    )
                    .expect("call is added");
            }
            request
        }
    }

    /// A client whose session advertises the WebSocket capability at `url`.
    /// Built on the real HTTP transport, which opens no connection until
    /// asked to.
    fn client_with_websocket_url(
        url: &str,
        authorization: crate::client::Authorization,
        net: Option<bifrost_net::Net>,
    ) -> Client {
        let session: crate::core::session::Session = serde_json::from_value(serde_json::json!({
            "capabilities": {
                "urn:ietf:params:jmap:websocket": {"url": url, "supportsPush": true}
            },
            "accounts": {},
            "primaryAccounts": {},
            "username": "user@example.test",
            "apiUrl": "https://jmap.invalid/api",
            "downloadUrl": "https://jmap.invalid/dl/{accountId}/{blobId}/{name}/{type}",
            "uploadUrl": "https://jmap.invalid/upload/{accountId}",
            "eventSourceUrl": "https://jmap.invalid/es",
            "state": "session-1"
        }))
        .expect("session fixture parses");
        let transport = crate::http_transport::HttpTransport::new_with_net(
            http::header::HeaderMap::new(),
            authorization,
            bifrost_net::AccountId("jmap-ws-url".to_string()),
            std::time::Duration::from_secs(5),
            false,
            Arc::new(std::collections::HashSet::new()),
            net,
        )
        .expect("transport builds");
        Client::with_transport(transport, session, "https://jmap.invalid/session")
            .expect("client builds")
    }

    /// The WebSocket URL comes from the server's own capability object, so
    /// an unparseable one or one with a non-websocket scheme is the
    /// provider's malformed session. Both used to surface as the caller's
    /// `InvalidUrl` (`Request(Malformed)`, "fix your request"). A scheme with
    /// no host (`wss:/push`) never reaches the connector: `http::Uri` refuses
    /// a scheme without an authority, so it is the unparseable case. All are
    /// refused before any connection is attempted, so this is hermetic.
    #[tokio::test]
    async fn an_unusable_websocket_capability_url_is_the_servers_malformed_session() {
        for (url, shape) in [
            ("https://jmap.invalid/ws", "non-websocket scheme"),
            ("wss://bad host/ws", "unparseable URI"),
            ("wss:/push", "scheme with no host"),
        ] {
            let error = client_with_websocket_url(
                url,
                crate::client::Authorization::Basic(http::HeaderValue::from_static("Basic dTpw")),
                None,
            )
            .connect_ws()
            .await
            .err()
            .expect("the URL is refused before any connection");
            let crate::Error::MalformedSessionUrl { property, detail } = error else {
                panic!("{shape}: expected MalformedSessionUrl, got {error:?}");
            };
            assert!(property.contains("websocket"), "{shape}: {property}");
            assert!(detail.contains(url), "{shape}: {detail}");
        }
    }

    fn scripted_upgrade(url: &str) -> (Client, tokio::io::DuplexStream) {
        use bifrost_net::test_support::{ScriptedDispatch, scripted_net};

        let script = ScriptedDispatch::new([]);
        let (stream, peer) = tokio::io::duplex(2048);
        script.push_upgrade_stream(stream);
        let mut config = bifrost_net::NetConfig::default();
        config.proxy = Some(bifrost_net::proxy::ProxyConfig::default());
        let client = client_with_websocket_url(
            url,
            crate::client::Authorization::Basic(http::HeaderValue::from_static("Basic dTpw")),
            Some(scripted_net(&script, config)),
        );
        (client, peer)
    }

    async fn connected() -> (
        Client,
        Pin<Box<impl Stream<Item = crate::Result<WebSocketMessage>>>>,
        straumr_ws::tokio::WebSocket<tokio::io::DuplexStream>,
    ) {
        let (client, peer) = scripted_upgrade("ws://jmap.invalid:8080/push?key=a%2Fb");
        let policy = straumr_ws::AcceptPolicy::new()
            .with_protocols(&["jmap"])
            .unwrap();
        let (stream, accepted) = tokio::join!(
            client.connect_ws(),
            straumr_ws::tokio::accept_with(peer, &policy),
        );
        let (socket, request) = accepted.unwrap();
        assert_eq!(request.host(), "jmap.invalid:8080");
        assert_eq!(request.target(), "/push?key=a%2Fb");
        (client, stream.unwrap(), socket)
    }

    #[tokio::test(start_paused = true)]
    async fn driver_answers_ping_and_releases_waiters_without_a_stream_poll() {
        use std::time::Duration;
        use tokio::time::timeout;

        let (client, stream, mut peer) = connected().await;
        client.disable_push_ws().await.unwrap();
        let disable = peer.recv().await.unwrap().unwrap();
        assert_eq!(
            disable.as_text(),
            Some(r#"{"@type":"WebSocketPushDisable"}"#)
        );
        let payload = straumr_ws::frame::ControlPayload::new(b"echo").unwrap();
        peer.send(Message::Ping(payload.clone())).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), peer.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Pong(payload)
        );

        let pending = &client.connection.pending;
        let waiter = pending.register("9".into(), pending.generation());
        drop(stream);
        assert!(matches!(
            futures::poll!(Box::pin(client.ws_ping())),
            std::task::Poll::Ready(Err(crate::Error::WebSocketSend(SendFailure::Unsent(_))))
        ));
        assert!(matches!(
            timeout(Duration::from_secs(1), waiter.response())
                .await
                .unwrap(),
            Err(crate::Error::WebSocketClosed)
        ));
        assert!(matches!(
            client.ws_ping().await,
            Err(crate::Error::WebSocketSend(SendFailure::Unsent(_)))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn driver_overflow_ends_the_session_after_the_queued_prefix() {
        let (client, mut stream, mut peer) = connected().await;
        for _ in 0..=FRAME_QUEUE {
            peer.send(r#"{"@type":"Unknown"}"#).await.unwrap();
        }
        // Wait for teardown before reading so the queue cannot drain.
        let sink = client.connection.sink.lock().await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            sink.as_ref().unwrap().writes.closed(),
        )
        .await
        .unwrap();
        for _ in 0..FRAME_QUEUE {
            assert!(matches!(
                stream.next().await,
                Some(Ok(WebSocketMessage::IgnoredFrame))
            ));
        }
        assert!(matches!(
            stream.next().await,
            Some(Err(crate::Error::WebSocketClosed))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn driver_cancelling_a_partial_write_retires_the_socket() {
        use tokio::io::AsyncReadExt;

        let (client, mut stream, peer) = connected().await;
        let mut wire = peer.into_inner();
        {
            let sink = client.connection.sink.lock().await;
            let send = sink.as_ref().unwrap().send(Message::Text("x".repeat(8192)));
            tokio::select! {
                byte = wire.read_u8() => assert_eq!(byte.unwrap(), 0x81),
                result = send => panic!("partial write completed: {result:?}"),
            }
        }
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
                .await
                .unwrap(),
            Some(Err(crate::Error::WebSocketClosed))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn driver_cancellation_after_flush_cannot_leave_uncommitted_push_state() {
        let (client, mut stream, mut peer) = connected().await;
        let mut send = Box::pin(client.disable_push_ws());
        assert!(futures::poll!(&mut send).is_pending());
        assert!(peer.recv().await.unwrap().unwrap().is_text());
        // The server has the frame, but the caller has not observed the
        // flush result and cannot commit its local subscription change.
        drop(send);
        // A new sender can acquire the lock before the task wakes up.
        // It must see an unsent refusal on this connection immediately.
        assert!(matches!(
            futures::poll!(Box::pin(client.ws_ping())),
            std::task::Poll::Ready(Err(crate::Error::WebSocketSend(SendFailure::Unsent(_))))
        ));
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
                .await
                .unwrap(),
            Some(Err(crate::Error::WebSocketClosed))
        ));
    }

    #[tokio::test]
    async fn driver_unoffered_protocol_is_a_capability_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, mut peer) = scripted_upgrade("ws://jmap.invalid/ws");
        let serve = async {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(peer.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            let key = request
                .lines()
                .find_map(|line| line.strip_prefix("sec-websocket-key: "))
                .unwrap();
            let accept = straumr_ws::accept_key(key.as_bytes());
            peer.write_all(format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Protocol: other\r\n\r\n",
                accept.as_str()
            ).as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.connect_ws(), serve);
        assert!(matches!(
            result,
            Err(crate::Error::WebSocketSetup(
                crate::WebSocketSetupError::Subprotocol(_)
            ))
        ));
    }

    #[tokio::test]
    async fn driver_wss_negotiates_tls_before_sending_the_upgrade() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut peer) = scripted_upgrade("wss://jmap.invalid/ws");
        let serve = async {
            assert_eq!(peer.read_u8().await.unwrap(), 0x16);
            peer.write_all(b"HTTP/1.1 400 Not TLS\r\n\r\n")
                .await
                .unwrap();
            peer.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::join!(client.connect_ws(), serve);
        let error = result.err().expect("the origin did not speak TLS");
        assert!(matches!(
            error,
            crate::Error::WebSocketSetup(crate::WebSocketSetupError::Tls(_))
        ));
    }

    /// The system gives up on the connection. Whatever phase that ends, it is
    /// the timeout that the client's own limit would report.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_timed_out_is_an_upgrade_timeout_in_every_phase() {
        use bifrost_net::test_support::{ScriptedDispatch, scripted_net};
        use std::io::ErrorKind::{ConnectionReset, TimedOut};
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

        struct Broken(std::io::ErrorKind);
        impl AsyncRead for Broken {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Err(self.0.into()))
            }
        }
        impl AsyncWrite for Broken {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        for (phase, url, proxy, kind, expected) in [
            ("upgrade", "ws://jmap.invalid/ws", "", TimedOut, "timeout"),
            (
                "origin TLS",
                "wss://jmap.invalid/ws",
                "",
                TimedOut,
                "timeout",
            ),
            (
                "proxy TLS",
                "wss://jmap.invalid/ws",
                "https://proxy.invalid",
                TimedOut,
                "timeout",
            ),
            (
                "CONNECT",
                "wss://jmap.invalid/ws",
                "http://proxy.invalid",
                TimedOut,
                "timeout",
            ),
            (
                "upgrade reset",
                "ws://jmap.invalid/ws",
                "",
                ConnectionReset,
                "websocket_handshake",
            ),
            (
                "origin TLS reset",
                "wss://jmap.invalid/ws",
                "",
                ConnectionReset,
                "tls",
            ),
        ] {
            let script = ScriptedDispatch::new([]);
            script.push_upgrade_stream(Broken(kind));
            let mut config = bifrost_net::NetConfig::default();
            // No certificate arrives. This leaves the roots of the host unread.
            config.dangerous_accept_invalid_certs = true;
            let mut proxies = bifrost_net::proxy::ProxyConfig::default();
            proxies.https = proxy.into();
            config.proxy = Some(proxies);
            let client = client_with_websocket_url(
                url,
                crate::client::Authorization::Basic(http::HeaderValue::from_static("Basic dTpw")),
                Some(scripted_net(&script, config)),
            );
            let error = client.connect_ws().await.err().expect(phase);
            assert_eq!(upgrade_error_kind(&error), expected, "{phase}: {error:?}");
            if let crate::Error::Transport(error) = &error {
                assert!(matches!(
                    error.net(),
                    Some(bifrost_net::Error::Timeout {
                        transmission_state: bifrost_net::TransmissionState::Unsent
                    })
                ));
            }
        }
    }

    /// The upgrade refuses a token as HTTP does, before it dials.
    #[tokio::test]
    async fn an_unframeable_token_is_refused_before_the_upgrade_dials() {
        use bifrost_net::test_support::{ScriptedDispatch, scripted_net};
        let script = ScriptedDispatch::new([]);
        let auth = crate::client::Authorization::from_credentials_for_test(
            crate::client::Credentials::bearer("token\n"),
        );
        let net = scripted_net(&script, bifrost_net::NetConfig::default());
        let client = client_with_websocket_url("ws://jmap.invalid/ws", auth, Some(net));
        let error = client.connect_ws().await.err().expect("refused");
        let crate::Error::Transport(error) = &error else {
            panic!("{error:?}");
        };
        assert!(matches!(
            error.net(),
            Some(bifrost_net::Error::InvalidRequest {
                field: bifrost_net::authorization::AUTHORIZATION_FIELD,
                ..
            })
        ));
        assert!(script.dials().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn trace_recorder_observes_ws_401_before_retry_timeout() {
        use bifrost_net::test_support::{ScriptedDispatch, scripted_net};
        use bifrost_net::trace::{AttemptRecording, ExchangeRecording, TraceParent, TraceRecorder};
        use bifrost_net::{
            AccessToken, AccountFuture, Error, NetConfig, TokenSource, TraceContext,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

        #[derive(Default)]
        struct Source(std::sync::atomic::AtomicBool);
        impl TokenSource for Source {
            fn current(&self) -> AccountFuture<Result<AccessToken, Error>> {
                Box::pin(async { Ok(AccessToken::new("old", None)) })
            }
            fn refresh(&self) -> AccountFuture<Result<AccessToken, Error>> {
                let refreshed = self.0.swap(true, std::sync::atomic::Ordering::Relaxed);
                let token = if refreshed { "new" } else { "old" };
                Box::pin(async move { Ok(AccessToken::new(token, None)) })
            }
        }

        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<(&'static str, TraceOutcome)>>>);

        struct UpgradeRecording {
            log: Log,
            span: u8,
        }

        impl TraceRecorder for Log {
            fn start_exchange(
                &self,
                method: &'static str,
                _parent: Option<TraceParent>,
            ) -> Option<(TraceContext, Box<dyn ExchangeRecording>)> {
                assert_eq!(method, "GET");
                Some((
                    TraceContext::new([1; 16], [1; 8], 1, None).unwrap(),
                    Box::new(UpgradeRecording {
                        log: self.clone(),
                        span: 1,
                    }),
                ))
            }
        }

        impl ExchangeRecording for UpgradeRecording {
            fn start_attempt(
                &mut self,
                method: &'static str,
                hop: u16,
            ) -> (TraceContext, Box<dyn AttemptRecording>) {
                assert_eq!((method, hop), ("GET", 0));
                self.span += 1;
                (
                    TraceContext::new([1; 16], [self.span; 8], 1, None).unwrap(),
                    Box::new(self.log.clone()),
                )
            }
            fn finish(self: Box<Self>, outcome: TraceOutcome) {
                self.log.0.lock().unwrap().push(("exchange", outcome));
            }
        }

        impl AttemptRecording for Log {
            fn finish(self: Box<Self>, outcome: TraceOutcome) {
                self.0.lock().unwrap().push(("attempt", outcome));
            }
        }

        async fn read_headers(peer: &mut tokio::io::DuplexStream) -> String {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(peer.read_u8().await.unwrap());
            }
            String::from_utf8(request).unwrap().to_ascii_lowercase()
        }

        let script = ScriptedDispatch::new([]);
        let (first, mut first_peer) = duplex(2048);
        let (second, mut second_peer) = duplex(2048);
        script.push_upgrade_stream(first);
        script.push_upgrade_stream(second);
        let log = Log::default();
        let mut config = NetConfig::default();
        config.proxy = Some(bifrost_net::proxy::ProxyConfig::default());
        config.trace_recorder = Some(Arc::new(log.clone()));
        let net = scripted_net(&script, config);
        let auth = crate::client::Authorization::from_credentials_for_test(
            crate::client::Credentials::Bearer(Arc::new(Source::default())),
        );
        let client = client_with_websocket_url("ws://jmap.invalid/ws", auth, Some(net));
        let serve = async {
            let first = read_headers(&mut first_peer).await;
            assert!(first.contains("authorization: bearer old\r\n"));
            assert!(first.contains(
                "traceparent: 00-01010101010101010101010101010101-0202020202020202-01\r\n"
            ));
            first_peer
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();

            let second = read_headers(&mut second_peer).await;
            assert!(second.contains("authorization: bearer new\r\n"));
            assert!(second.contains(
                "traceparent: 00-01010101010101010101010101010101-0303030303030303-01\r\n"
            ));
        };
        // The second peer remains open, so the upgrade waits for the outer deadline.
        let (result, ()) = tokio::join!(client.connect_ws(), serve);
        assert_eq!(
            upgrade_error_kind(&result.err().expect("upgrade timed out")),
            "timeout"
        );
        assert_eq!(
            *log.0.lock().unwrap(),
            [
                (
                    "attempt",
                    TraceOutcome::Response(http::StatusCode::UNAUTHORIZED)
                ),
                ("attempt", TraceOutcome::Failed("timeout")),
                ("exchange", TraceOutcome::Failed("timeout")),
            ]
        );
    }

    #[cfg(feature = "calendars")]
    #[tokio::test]
    async fn calendar_alert_frame_becomes_a_push_notification() {
        let frame = r#"{"@type":"CalendarAlert","accountId":"a1","calendarEventId":"e1","uid":"u1","alertId":"al1"}"#;

        let out = decode(vec![Ok(Message::text(frame.to_string()))]).await;

        assert_eq!(out.len(), 1);
        let Ok(WebSocketMessage::PushNotification(PushObject::CalendarAlert(alert))) = &out[0]
        else {
            panic!("expected CalendarAlert, got {:?}", out[0]);
        };
        assert_eq!(alert.alert_id, "al1");
        assert_eq!(alert.recurrence_id, None);
    }
}

#[cfg(test)]
mod bandwidth_tests {
    use super::*;
    use bifrost_net::{BandwidthBudget, BandwidthDirection, MeteredStream};
    use futures::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::{Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn large_websocket_send_reaches_peer_in_paced_slices() {
        let budget = BandwidthBudget::new(Some(16));
        let (stream, mut peer) = duplex(1024);
        let meter = bifrost_net::BandwidthMeter::new();
        let id = bifrost_net::AccountId("websocket".to_owned());
        meter.register_account(id.clone());
        let observed = meter.account(id);
        let mut ws = straumr_ws::tokio::WebSocket::from_upgraded(
            MeteredStream::new(stream, budget).with_meter_sink(Some(observed.sink_handle())),
            &[],
            straumr_ws::Connection::try_client().unwrap(),
        );
        let start = Instant::now();
        let mut send = Box::pin(ws.send(Message::text("x".repeat(64))));
        assert!(
            (&mut send).now_or_never().is_none(),
            "a 70-byte frame at 16 B/s cannot go out in one burst"
        );
        send.await.unwrap();
        // A masked 64-byte client frame has six header bytes. However the
        // library splits header and payload into writes, seventy bytes at
        // 16 B/s with one second of burst credit finish at 70/16 - 1 s.
        assert_eq!(start.elapsed(), Duration::from_millis(3375));
        let mut buf = [0; 128];
        let mut received = 0;
        while received < 70 {
            received += peer.read(&mut buf[received..]).await.unwrap();
        }
        assert_eq!(received, 70);
        assert_eq!(observed.bytes_out(), 70);
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_frames_are_admitted_once_including_headers() {
        let payload = br#"{"@type":"StateChange","changed":{}}"#;
        let mut frame = vec![0x81, u8::try_from(payload.len()).unwrap()];
        frame.extend_from_slice(payload);
        let len = frame.len();
        let budget = BandwidthBudget::new(Some(u64::try_from(len).unwrap()));
        let (stream, mut peer) = duplex(1024);
        peer.write_all(&frame).await.unwrap();
        peer.write_all(&frame).await.unwrap();
        let ws = straumr_ws::tokio::WebSocket::from_upgraded(
            MeteredStream::new(stream, budget.clone()),
            &[],
            straumr_ws::Connection::try_client().unwrap(),
        );
        let pending = Arc::new(PendingRequests::new());
        let mut decoded = Box::pin(frame_stream(ws, pending, 0, |_| {}));
        let start = Instant::now();
        for _ in 0..2 {
            assert!(matches!(
                decoded.next().await.unwrap().unwrap(),
                WebSocketMessage::PushNotification(_)
            ));
        }
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        // Exactly two full frames were charged, with no message-level debit.
        let next = budget.reserve(BandwidthDirection::Inbound, len);
        assert_eq!(
            next.ready_at().duration_since(start),
            Duration::from_secs(2)
        );
    }
}
