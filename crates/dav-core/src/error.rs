//! Shared DAV error constructors and HTTP provider policy.
//!
//! HTTP status interpretation belongs to bifrost-net. DAV supplies the lock
//! conflict override, resource identity and account throttle policy; its two
//! dialects share construction and differ in their resource, protocol stamp
//! and local argument field label.

#[cfg(test)]
use bifrost_types::ServerCause;
use bifrost_types::{
    AbsenceEvidence, AccountError, AccountErrorBuilder, AccountErrorKind, AccountOperation,
    AttemptCause, Cause, DiagnosticText, PrimaryCause, Protocol, ProtocolErrorKind, RequestCause,
    RequestErrorKind, ResourceKind, RetryHint, ServerErrorKind, TransmissionState, TransportCause,
    TransportErrorKind, WireCause,
};
use http::StatusCode;

/// Which DAV dialect an error is being minted for.
///
/// Carries the three values that distinguish the two otherwise identical error
/// surfaces, so a caller cannot mix a CalDAV `Protocol` stamp with a CardDAV
/// `ResourceKind`.
/// This is a closed dispatch dialect, not another account protocol registry.
/// Its conversion is exhaustive here, in the same crate that owns the dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavProtocol {
    CalDav,
    CardDav,
}

impl DavProtocol {
    fn identity(self) -> bifrost_types::AccountErrorContext {
        bifrost_types::AccountErrorContext::new(None, self.protocol())
    }

    #[must_use]
    pub fn protocol(self) -> Protocol {
        match self {
            Self::CalDav => Protocol::CalDav,
            Self::CardDav => Protocol::CardDav,
        }
    }

    /// The resource a bare status refers to when the request addresses a
    /// collection (PROPFIND, REPORT, discovery, a schedule outbox POST), or
    /// when the caller does not say what it addressed. CalDAV collections are
    /// calendars; CardDAV keeps its long-standing `Contact` for every status.
    #[must_use]
    pub fn resource(self) -> ResourceKind {
        match self {
            Self::CalDav => ResourceKind::Calendar,
            Self::CardDav => ResourceKind::Contact,
        }
    }

    /// The resource a status refers to when the request addresses ONE item
    /// resource (GET, PUT, DELETE or MOVE of a single event or vCard). For
    /// CardDAV this is the same `Contact` as [`Self::resource`].
    #[must_use]
    pub fn item_resource(self) -> ResourceKind {
        match self {
            Self::CalDav => ResourceKind::Event,
            Self::CardDav => ResourceKind::Contact,
        }
    }

    /// The XML namespace the dialect defines its own elements and
    /// preconditions in.
    #[must_use]
    pub fn namespace(self) -> &'static str {
        match self {
            Self::CalDav => crate::xml::CALDAV_NAMESPACE,
            Self::CardDav => crate::xml::CARDDAV_NAMESPACE,
        }
    }

    /// The protocol's name as it appears in support-only diagnostics.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::CalDav => "CalDAV",
            Self::CardDav => "CardDAV",
        }
    }

    /// The `field` label on a locally-refused request.
    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            Self::CalDav => "caldav",
            Self::CardDav => "carddav",
        }
    }

    /// The RFC 6764 well-known service name discovery probes first
    /// (`/.well-known/caldav`, `/.well-known/carddav`).
    #[must_use]
    pub fn well_known_service(self) -> &'static str {
        match self {
            Self::CalDav => "caldav",
            Self::CardDav => "carddav",
        }
    }
}

#[must_use]
pub fn unsupported_error(operation: AccountOperation, protocol: DavProtocol) -> AccountError {
    AccountError::unsupported(operation, protocol.protocol())
}

/// The server answered, and what it answered says the resource named by `id`
/// is not there - a GET that returned a calendar resource holding no VEVENT is
/// the one caller.
///
/// Carries an ACKNOWLEDGED attempt, as [`status_error`] does: the verdict is
/// read out of a server answer, so nothing about it is a local refusal. It
/// carried none for a while, which read as `Unsent` in telemetry and support
/// exports, while CardDAV's `not_found_error` - built on [`status_error`] -
/// stamped `Acknowledged` for the same kind of answer. Not for a local
/// refusal: that is [`local_error`].
///
/// Its evidence is `Local` all the same: the server returned a resource,
/// and it is the client that reads a calendar object lacking the requested
/// component or recurrence instance as the event being gone. The series can
/// survive while one instance is not there, so no consumer may settle an
/// item's absence on it.
#[must_use]
pub fn not_found_error(
    operation: AccountOperation,
    id: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    // Always about one item resource the server returned.
    AccountErrorBuilder::new(PrimaryCause::Request(RequestCause::NotFound {
        what: protocol.item_resource(),
        id: Some(id.into()),
        evidence: AbsenceEvidence::Local,
    }))
    .push_cause(Cause::Attempt(AttemptCause::new(
        TransmissionState::Acknowledged,
    )))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid account error classification")
}

/// A server answer that decoded but lacks a property the request exists to
/// read - a principal lookup naming no `current-user-principal`, a principal
/// naming no calendar or addressbook home.
///
/// `Protocol(MissingField)` rather than [`parse_error`]'s `ParseFailed`: the
/// document parsed, it just did not say what it had to. Both derive
/// `ProviderContractViolation`; the kind is what tells an operator which of the
/// two happened. Carries an ACKNOWLEDGED attempt for the same reason
/// [`parse_error`] does.
///
/// Deliberately NOT an arm of [`should_fallback_discovery`]. A well-known probe
/// naming no principal already falls back, as a successful lookup returning
/// nothing rather than as an error; the only producers of this kind are the
/// configured-base leg and the steps after the principal, whose failures must
/// propagate.
#[must_use]
pub fn missing_field_error(
    operation: AccountOperation,
    message: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::Protocol {
        kind: ProtocolErrorKind::MissingField,
        wire: WireCause::MalformedResponse {
            protocol: protocol.protocol(),
            detail: Some(DiagnosticText::support_only(message)),
        },
    })
    .push_cause(Cause::Attempt(AttemptCause::new(
        TransmissionState::Acknowledged,
    )))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid account error classification")
}

#[must_use]
pub fn local_error(
    operation: AccountOperation,
    message: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::Request(RequestCause::InvalidArgument {
        field: Some(protocol.field()),
        message: Some(DiagnosticText::support_only(message)),
    }))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid account error classification")
}

/// A resource found changed since the body a write was built from was read,
/// before the write was sent. `ConcurrencyConflict` with an unsent attempt:
/// the consumer refreshes and decides again, as it would after a 412.
#[must_use]
pub fn changed_elsewhere_error(
    operation: AccountOperation,
    message: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::State(
        bifrost_types::StateCause::ConcurrencyConflict,
    ))
    .push_cause(Cause::Attempt(AttemptCause::new(TransmissionState::Unsent)))
    .context(protocol.identity())
    .operation(operation)
    .text(DiagnosticText::support_only(message))
    .try_build()
    .expect("valid account error classification")
}

/// Answer a caller's version for an update that writes nothing, so that no
/// request carries it as a precondition. The read that showed there is nothing
/// to write has to be of that version: another read could speak for a
/// different one. RFC 4791 section 5.3.4 and RFC 6352 section 6.3.2.3 require
/// a strong entity tag on the GET of an item; on a server that sends none the
/// guard cannot be kept, and the caller is told so.
pub fn verify_unwritten_version(
    expected: &str,
    read: Option<&bifrost_types::ServerVersion>,
    operation: AccountOperation,
    protocol: DavProtocol,
) -> Result<(), AccountError> {
    use bifrost_types::EntityTag;

    match read.and_then(bifrost_types::ServerVersion::entity_tag) {
        Some(tag @ EntityTag::Strong(_)) => {
            if tag.clone().normalized() == EntityTag::parse(expected).normalized() {
                Ok(())
            } else {
                Err(changed_elsewhere_error(
                    operation,
                    "the item changed since the version the caller read",
                    protocol,
                ))
            }
        }
        _ => Err(unsupported_error(operation, protocol)),
    }
}

/// A server response whose body will not decode into what the request asked
/// for.
///
/// Carries an ACKNOWLEDGED attempt, as [`status_error`] does: there is a body
/// to fail to parse only because the server answered. Every caller hands this
/// a body the server sent - a Multi-Status, a discovery property, an iCalendar
/// or vCard resource - and none uses it for local input, which is what
/// [`local_error`] is for.
#[must_use]
pub fn parse_error(
    operation: AccountOperation,
    message: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::Protocol {
        kind: ProtocolErrorKind::ParseFailed,
        wire: WireCause::MalformedResponse {
            protocol: protocol.protocol(),
            detail: Some(DiagnosticText::support_only(message)),
        },
    })
    .push_cause(Cause::Attempt(AttemptCause::new(
        TransmissionState::Acknowledged,
    )))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid account error classification")
}

/// A transport failure raised BEFORE any byte of the request left this process.
///
/// The attempt is `Unsent`, not `InFlight`. The sole production caller is
/// `auth_headers`, which reaches here when the token source cannot mint a
/// credential - there is no request on the wire, and nothing at the target to
/// reconcile against. Claiming `InFlight` made a non-idempotent operation derive
/// `Reconcile(CheckTarget)` and sent the consumer probing for a resource that was
/// never written; `Unsent` derives `Retry(SameRequest)`, which is what a failed
/// token read deserves. Wire-level transmission evidence comes from
/// `bifrost_net::into_account_error`, called with DAV's
/// explicit account throttle policy, which carries the state the transport
/// actually observed.
#[must_use]
pub fn transport_error(
    operation: AccountOperation,
    message: impl Into<String>,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::Transport(TransportCause::new(
        TransportErrorKind::Network,
        Some(DiagnosticText::support_only(message)),
    )))
    .push_cause(Cause::Attempt(AttemptCause::new(TransmissionState::Unsent)))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid account error classification")
}

/// A response body that exceeded the buffered ceiling.
///
/// Classified `Protocol(PartialResponse)` with an ACKNOWLEDGED attempt: the
/// request reached the server and may have taken effect, so a non-idempotent
/// mutation must reconcile rather than replay blindly.
#[must_use]
pub fn response_read_error(
    operation: AccountOperation,
    message: String,
    protocol: DavProtocol,
) -> AccountError {
    AccountErrorBuilder::new(PrimaryCause::Protocol {
        kind: ProtocolErrorKind::PartialResponse,
        wire: WireCause::MalformedResponse {
            protocol: protocol.protocol(),
            detail: Some(DiagnosticText::support_only(message)),
        },
    })
    .push_cause(Cause::Attempt(AttemptCause::new(
        TransmissionState::Acknowledged,
    )))
    .context(protocol.identity())
    .operation(operation)
    .try_build()
    .expect("valid acknowledged response-overflow classification")
}

/// Classify a non-2xx status the server answered.
///
/// DAV declares lock refusal 423 as a conflict alongside the shared 409/412
/// state-refresh classification. A 410 is cursor invalid
/// only on sync-collection; that caller interprets it before this generic
/// resource ladder. A 400/422 remains malformed and 408/502/503/504 unavailable,
/// matching the shared HTTP classification. `retry_hint` is the response's
/// `Retry-After` as bifrost-net anchored it when the response arrived
/// (`DavResponse::retry_after`), never reparsed from its headers: a reparse
/// here would restart a relative wait at classification time. Synthetic
/// member statuses pass `None` because a 207 member has no separate HTTP
/// headers.
///
/// Every status here is one the server sent - on the response line, or as the
/// member status of a 207 whose every response failed - so the error carries an
/// ACKNOWLEDGED attempt, the transmission evidence `bifrost-net` stamps on the
/// status-bearing failures it classifies itself. It moves no recovery class
/// today (`derive` treats an acknowledged attempt like an unsent one on every
/// kind this ladder mints), but its absence read as `Unsent` in the telemetry
/// and support exports, which claimed the request never left the process.
#[must_use]
pub fn status_error(
    retry_hint: Option<RetryHint>,
    operation: AccountOperation,
    status: StatusCode,
    body: String,
    protocol: DavProtocol,
) -> AccountError {
    status_error_for(
        retry_hint,
        operation,
        status,
        body,
        protocol,
        protocol.resource(),
    )
}

/// [`status_error`] for a request that addresses ONE item resource: the
/// 403 / 404 name [`DavProtocol::item_resource`] instead of the collection.
#[must_use]
pub fn item_status_error(
    retry_hint: Option<RetryHint>,
    operation: AccountOperation,
    status: StatusCode,
    body: String,
    protocol: DavProtocol,
) -> AccountError {
    status_error_for(
        retry_hint,
        operation,
        status,
        body,
        protocol,
        protocol.item_resource(),
    )
}

fn status_error_for(
    retry_hint: Option<RetryHint>,
    operation: AccountOperation,
    status: StatusCode,
    body: String,
    protocol: DavProtocol,
    resource: ResourceKind,
) -> AccountError {
    let policy = http_error_policy(resource);
    let class = bifrost_net::classify_status(status.as_u16(), None, retry_hint, &policy.status);
    let builder = AccountErrorBuilder::new(policy.apply_throttle(class))
        .push_cause(Cause::Attempt(AttemptCause::new(
            TransmissionState::Acknowledged,
        )))
        .context(protocol.identity())
        .operation(operation)
        .status(Some(status.as_u16()));
    let mut builder = builder;
    // A refusal body can echo Authorization, cookies or submitted content.
    // Support consent is not credential consent: retain size, never raw text.
    if !body.is_empty() {
        builder = builder.text(DiagnosticText::support_only(format!(
            "DAV response body omitted ({} bytes)",
            body.len()
        )));
    }
    builder
        .try_build()
        .expect("valid account error classification")
}

// This fold chooses a failed leg, not a general ordering of engine actions.
// Its production inputs are multiget, filtered-query and directory-query legs:
// HTTP failures, malformed XML, and member statuses. Cursor invalidation is
// minted only by CalDAV sync_events, a single sync-collection REPORT whose
// error propagates directly to the account; it never enters this fold. Neither
// these legs nor their net context (which has no cursor scope) mint DisableScope.
// Shared severity orders remediation classes, not individual engine actions.
// If a cursor-bearing leg is added, preserve its scope/action explicitly rather
// than assuming severity can order restart and termination.
/// Keep whichever of two errors a consumer most needs to act on.
///
/// A multi-leg REPORT can fail several ways at once; the surviving error is the
/// one whose recovery class demands the most, so a 401 in one leg is never
/// buried under a retryable 503 in another.
#[must_use]
pub fn worse_recovery(
    current: Option<AccountError>,
    candidate: AccountError,
) -> Option<AccountError> {
    match current {
        Some(existing) if existing.recovery().severity() >= candidate.recovery().severity() => {
            Some(existing)
        }
        _ => Some(candidate),
    }
}

/// The dialect precondition elements a server names when it refuses to RUN a
/// report's filter, as opposed to refusing the caller. RFC 4791 section 7.8
/// and RFC 6352 section 8.6 define them in the dialect's own namespace.
///
/// The status alone (403) cannot tell "I do not implement that filter" apart
/// from "you may not read this collection", so the condition is read from the
/// body's `DAV:error` document (RFC 4918 section 16) by structure: a direct
/// child of the root, in the right namespace. Diagnostic text that merely
/// spells a condition's name names nothing.
const FILTER_PRECONDITIONS: [&str; 3] = ["supported-filter", "supported-collation", "valid-filter"];

/// Does `body` name the condition `local` in the namespace `namespace`?
///
/// Besides a declared namespace, `XmlName::is` admits the undeclared `D:` and
/// unprefixed spellings of `DAV:`. For a dialect condition the undeclared `C:`
/// prefix is admitted too: servers emit it without a declaration as they do
/// `D:`, and it is the conventional prefix of both dialects. No other
/// undeclared prefix counts.
#[must_use]
pub fn names_dav_condition(body: &str, namespace: &str, local: &str) -> bool {
    crate::xml::dav_error_conditions(body).iter().any(|name| {
        name.is(namespace, local)
            || (namespace != crate::xml::DAV_NAMESPACE
                && name.local() == local
                && name.namespace().is_none()
                && name.prefix() == Some("C"))
    })
}

/// Does this REPORT rejection mean "I will not run that filter" rather than
/// "no"?
///
/// The filtered listing lanes push their predicate to the server so a page can
/// be sliced before anything is hydrated. A server that will not run the filter
/// must not fail the call: the lane degrades to listing the collection and
/// matching locally, which is what both crates did unconditionally before.
/// Only three answers mean that, and each is a statement about the REPORT
/// rather than about the credential:
///
/// - `400`, the catch-all for a body the server would not process. Servers that
///   implement no query filter at all answer this, with no precondition
///   element to inspect.
/// - `501`, an explicit "not implemented".
/// - `405`, the server refusing the REPORT method itself. It is the same
///   answer one layer down - there is no query to run - and it reaches these
///   lanes from static-ish or proxy-fronted deployments. Degrading it matters
///   most for the cursor listing lane, whose alternative is failing a sync that
///   the unfiltered PROPFIND would have served.
/// - `403` whose `DAV:error` names one of [`FILTER_PRECONDITIONS`] in the
///   dialect's namespace, or `DAV:supported-report` (RFC 3253 section 3.6). A
///   bare 403 is deliberately NOT degraded: it is far more often a permission
///   refusal, and swallowing it into a whole-collection walk would replace a
///   classified `NoPermission` with whatever the listing happens to answer. A
///   403 whose body is not a `DAV:error` document is bare, whatever its text
///   says.
///
/// `401` is never here. A stale credential must reach the consumer as a
/// reauthorize signal, not as a quietly narrower search.
#[must_use]
pub fn filter_unsupported(status: StatusCode, body: &str, dav: DavProtocol) -> bool {
    if status == StatusCode::BAD_REQUEST
        || status == StatusCode::NOT_IMPLEMENTED
        || status == StatusCode::METHOD_NOT_ALLOWED
    {
        return true;
    }
    status == StatusCode::FORBIDDEN
        && (names_dav_condition(body, crate::xml::DAV_NAMESPACE, "supported-report")
            || FILTER_PRECONDITIONS
                .iter()
                .any(|condition| names_dav_condition(body, dav.namespace(), condition)))
}

/// Did the server refuse a filtered REPORT because its result set exceeds the
/// server's limit (RFC 4791 section 7.8, `DAV:number-of-matches-within-limits`)?
///
/// Kept apart from [`filter_unsupported`] on purpose: it is a degrade signal
/// only where a lane can fall back to listing the collection, which is the
/// shared href-query leg. A caller with no fallback (CardDAV directory search
/// turns `filter_unsupported` into `Unsupported`) must keep reading it as the
/// error it is. A generous prefilter (CalDAV's ATTENDEE presence leg) can hit
/// the limit for a selective user query, and shrinking the page cannot help,
/// since the REPORT runs before slicing.
///
/// Only `403` and `507` whose `DAV:error` names the `DAV:` condition count
/// ([`names_dav_condition`]). A bare `507`, one naming a storage condition
/// (`quota-not-exceeded`, `sufficient-disk-space`), or one whose diagnostic
/// text merely mentions the limit keeps its own classification.
#[must_use]
pub fn match_limit_exceeded(status: StatusCode, body: &str) -> bool {
    (status == StatusCode::FORBIDDEN || status == StatusCode::INSUFFICIENT_STORAGE)
        && names_dav_condition(
            body,
            crate::xml::DAV_NAMESPACE,
            "number-of-matches-within-limits",
        )
}

/// Does this well-known PROBE failure mean "this is not a discovery endpoint"?
///
/// Applied to the `/.well-known/<dialect>` attempt ONLY, never to a request
/// against the configured base URL, so widening it cannot mask a real failure
/// of the account itself. Its one caller is the shared principal walk,
/// `DavDispatch::discover_current_user_principal`, which feeds it the raw `Err`
/// of a principal lookup whose XML decode is part of the lookup, so a body that
/// will not parse reaches it as an error like any other probe answer.
///
/// A 401 or 403 still fails the open: those are answers from a discovery
/// endpoint that exists and refused the credential, and quietly retrying the
/// base URL would turn a reauthorization signal into a confusing later failure.
///
/// Five answers mean the endpoint simply is not there:
/// - 404, the spec-correct one (`NotFound` naming the dialect's own resource).
/// - 405 Method Not Allowed, what a static site or a proxy in front of the DAV
///   path answers a PROPFIND on the origin root with. Accepting only 404 failed
///   the open on deployments whose configured base URL works perfectly.
/// - A locally-refused redirect (`Request(Malformed)` from the redirect walk).
///   RFC 6764's canonical shape is a well-known that redirects to another host,
///   and that host cannot be admitted to the credential-origin set before
///   discovery has authenticated anything - so the walk refuses it locally, and
///   that refusal is evidence about the probe, not about the account.
/// - A body that will not parse as DAV XML (`Protocol(ParseFailed)`). A front
///   end sitting on the origin root answers a PROPFIND with `200 text/html` and
///   its index page as often as it answers 404 or 405 - the same deployment
///   shape, one status apart - and an HTML document fails the XML parse rather
///   than decoding as an empty multistatus. Without this arm that deployment
///   fails the open while the identical one answering an empty 207 falls back
///   and works.
/// - A redirect the walk will not follow (`Protocol(ContractViolation)`): a
///   chain past the hop cap, or a `Location` that will not resolve or decode.
///   These classify as the transport's own redirect failures do, a provider
///   contract violation. That is honest about blame, and without this arm it
///   would silently narrow the predicate: as `Request(Malformed)` they used to
///   fall back through the refused-redirect arm above.
///   A well-known that loops is a probe answer nobody can use, the same shape as
///   one that will not parse, and the fallback's fresh lookup against the
///   configured base cannot inherit anything from it. Net's shared redirect
///   walk produces these failures; the dispatcher maps an oversized body to
///   `Protocol(PartialResponse)` before the transport's mapping is reached.
///
/// The one `Request(Malformed)` that fails the open is an access token no header
/// can carry. It says nothing about the endpoint, and the base leg would report
/// it without the 401 that the probe may have drawn before the token changed.
///
/// Do NOT narrow the parse-failure arm. ANY `Protocol(ParseFailed)` from the
/// well-known principal lookup triggers the fallback, INCLUDING malformed or truncated DAV
/// XML from a genuine discovery endpoint. The predicate cannot distinguish that
/// from a non-DAV body: both arrive here as an XML parse failure with no headers
/// available, so the distinction is unobtainable at this seam rather than merely
/// unimplemented. It is safe because the fallback cannot accept bad data - it
/// performs a FRESH principal lookup against the configured base URL, requires
/// its result, and runs the subsequent discovery normally; nothing partially
/// parsed from the failed probe is reused, no origin from it is admitted, and
/// both the base leg and everything after the principal still propagate their
/// failures. The most a fallback can do is prefer the user-configured endpoint
/// over a probe that would not parse. The cost is a lost DIAGNOSTIC: an operator
/// does not learn that the well-known endpoint is serving truncated XML. That
/// cost is deliberately accepted here; it is not an open defect.
///
/// The arm stays safe precisely because it is probe-scoped: a garbage document
/// from the CONFIGURED base URL is a real contract violation and still fails,
/// because the base leg never consults this predicate.
#[must_use]
pub fn should_fallback_discovery(error: &AccountError, protocol: DavProtocol) -> bool {
    match error.kind() {
        AccountErrorKind::NotFound(resource) => *resource == protocol.resource(),
        AccountErrorKind::Request(RequestErrorKind::Malformed) => !matches!(
            error.chain().outermost(),
            Cause::Request(RequestCause::InvalidArgument {
                field: Some(bifrost_net::authorization::AUTHORIZATION_FIELD),
                ..
            })
        ),
        AccountErrorKind::Protocol(
            ProtocolErrorKind::ParseFailed | ProtocolErrorKind::ContractViolation,
        )
        | AccountErrorKind::Server(ServerErrorKind::Error { status: Some(405) }) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bifrost_types::RecoveryClass;

    #[test]
    fn status_diagnostics_do_not_retain_echoed_secrets() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            let error = status_error(
                None,
                AccountOperation::EventGet,
                StatusCode::FORBIDDEN,
                "Authorization: Bearer echoed-secret; Cookie: session-secret".to_string(),
                protocol,
            );
            assert_eq!(error.diagnostics().status, Some(403));
            assert_eq!(error.diagnostics().text.len(), 1);
            assert!(error.diagnostics().text[0].as_str().contains("bytes"));
            assert!(!format!("{error:?}").contains("secret"));
            assert!(
                error
                    .diagnostics()
                    .text
                    .iter()
                    .all(|text| !text.as_str().contains("secret"))
            );
        }
    }

    #[test]
    fn status_headers_preserve_retry_timing_and_account_throttle_scope() {
        use bifrost_types::ThrottleScope;
        let mut headers = http::header::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            "300".parse().expect("valid header"),
        );
        // bifrost-net anchors a delta when the response arrives; the ladder
        // must carry that anchored deadline through untouched.
        let received = tokio::time::Instant::now();
        let hint = bifrost_net::request::retry_after_hint(&headers, received);
        assert_eq!(
            hint,
            Some(RetryHint::Until(
                received + std::time::Duration::from_secs(300)
            ))
        );
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            for status in [429, 503, 507, 408, 502, 504] {
                let error = status_error(
                    hint,
                    AccountOperation::EventGet,
                    StatusCode::from_u16(status).expect("valid status"),
                    String::new(),
                    protocol,
                );
                assert!(error.chain().iter().any(|cause| matches!(cause,
                    Cause::Server(ServerCause::RateLimited { throttle: _,  retry_hint }
                        | ServerCause::Unavailable { retry_hint }
                        | ServerCause::QuotaExhausted { throttle: _,  retry_hint }) if *retry_hint == hint)));
                let RecoveryClass::Retry(advice) = error.recovery() else {
                    panic!("temporary/quota status must retain retry advice: {error:?}");
                };
                assert_eq!(advice.retry_hint, hint);
                if matches!(status, 429 | 507) {
                    assert_eq!(advice.throttle_scope, Some(ThrottleScope::Account));
                }
            }
            for status in [400, 422] {
                assert_eq!(
                    status_error(
                        hint,
                        AccountOperation::EventGet,
                        StatusCode::from_u16(status).expect("valid status"),
                        String::new(),
                        protocol
                    )
                    .recovery(),
                    &RecoveryClass::ClientBug
                );
            }
        }
    }

    #[test]
    fn status_headers_preserve_absolute_and_elapsed_retry_dates() {
        // Fixed dates keep this independent of the wall clock. Both must stay At,
        // even when the date has elapsed, rather than being dropped or relativized.
        for (value, seconds) in [
            ("Thu, 01 Jan 1970 00:00:00 GMT", 0),
            ("Fri, 01 Jan 2100 00:00:00 GMT", 4_102_444_800),
        ] {
            let mut headers = http::header::HeaderMap::new();
            headers.insert(
                http::header::RETRY_AFTER,
                value.parse().expect("valid header"),
            );
            let hint = Some(RetryHint::At(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
            ));
            assert_eq!(
                bifrost_net::request::retry_after_hint(&headers, tokio::time::Instant::now()),
                hint
            );
            for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
                for status in [429, 503, 507, 408, 502, 504] {
                    let error = status_error(
                        hint,
                        AccountOperation::EventGet,
                        StatusCode::from_u16(status).expect("valid status"),
                        String::new(),
                        protocol,
                    );
                    assert!(error.chain().iter().any(|cause| matches!(cause,
                        Cause::Server(ServerCause::RateLimited { throttle: _,  retry_hint }
                            | ServerCause::Unavailable { retry_hint }
                            | ServerCause::QuotaExhausted { throttle: _,  retry_hint }) if *retry_hint == hint)));
                    let RecoveryClass::Retry(advice) = error.recovery() else {
                        panic!("temporary/quota status must retain retry advice: {error:?}");
                    };
                    assert_eq!(advice.retry_hint, hint);
                }
            }
        }
    }

    /// Migrated from both crates, which each pinned it for one dialect. The
    /// probe falls back on "not a discovery endpoint" answers and only those: a
    /// credential refusal must still fail the open.
    #[test]
    fn discovery_falls_back_on_not_found_405_and_a_refused_redirect() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            let status = |status| {
                status_error(
                    None,
                    AccountOperation::Discover,
                    status,
                    String::new(),
                    protocol,
                )
            };

            assert!(!should_fallback_discovery(
                &status(StatusCode::UNAUTHORIZED),
                protocol
            ));
            assert!(!should_fallback_discovery(
                &status(StatusCode::FORBIDDEN),
                protocol
            ));
            assert!(!should_fallback_discovery(
                &status(StatusCode::INTERNAL_SERVER_ERROR),
                protocol
            ));

            assert!(should_fallback_discovery(
                &status(StatusCode::NOT_FOUND),
                protocol
            ));
            // A static site or proxy in front of the DAV path answers a
            // PROPFIND on the origin root with 405.
            assert!(should_fallback_discovery(
                &status(StatusCode::METHOD_NOT_ALLOWED),
                protocol
            ));
            // RFC 6764's canonical redirect to another host, refused locally
            // by the credential-origin gate before any request went out.
            assert!(should_fallback_discovery(
                &local_error(
                    AccountOperation::Discover,
                    "redirect to an unadmitted origin",
                    protocol,
                ),
                protocol
            ));
            // The origin root answered 200 with a body that will not parse as
            // DAV XML. An index page is the readable case; a truncated DAV
            // document reaches the predicate identically, which is why it
            // admits both.
            assert!(should_fallback_discovery(
                &parse_error(AccountOperation::Discover, "XML parse error", protocol),
                protocol
            ));
            // A redirect the walk will not follow, classified as the transport
            // classifies its own. It fell back as `Request(Malformed)` before
            // it was reclassified, and must keep doing so.
            assert!(should_fallback_discovery(
                &into_redirect_loop(protocol),
                protocol
            ));
            // A missing discovery property is minted only by the base leg and
            // the steps after the principal, never by the probe (a probe naming
            // no principal falls back as an empty success), so it must not
            // widen the predicate.
            assert!(!should_fallback_discovery(
                &missing_field_error(
                    AccountOperation::Discover,
                    "missing calendar-home-set",
                    protocol,
                ),
                protocol
            ));
        }
    }

    fn into_redirect_loop(protocol: DavProtocol) -> AccountError {
        bifrost_net::into_account_error(
            bifrost_net::Error::RedirectLoop { hops: 11 },
            bifrost_net::NetErrorContext {
                provider: None,
                protocol: protocol.protocol(),
                operation: AccountOperation::Discover,
                scope: None,
            },
            None,
        )
    }

    fn acknowledged(error: &AccountError) -> bool {
        error.chain().iter().any(|cause| {
            matches!(
                cause,
                Cause::Attempt(attempt)
                    if attempt.transmission_state == TransmissionState::Acknowledged
            )
        })
    }

    /// A status the server answered, and a body it sent that will not parse,
    /// both carry an ACKNOWLEDGED attempt; a local refusal and a pre-send
    /// transport failure do not.
    ///
    /// Against the code before the attempt was stamped, every `status_error` and
    /// `parse_error` assertion fails: neither pushed an attempt, so the chain
    /// read as `Unsent`. The recovery half pins that the evidence moves no
    /// class: a 503 on a NON-idempotent create still retries (an acknowledged
    /// answer is a refusal, not a drop), and a 404 is still a refusal.
    #[test]
    fn a_server_answer_carries_acknowledged_transmission_evidence() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            for status in [
                StatusCode::BAD_REQUEST,
                StatusCode::UNAUTHORIZED,
                StatusCode::FORBIDDEN,
                StatusCode::NOT_FOUND,
                StatusCode::CONFLICT,
                StatusCode::PRECONDITION_FAILED,
                StatusCode::TOO_MANY_REQUESTS,
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::INSUFFICIENT_STORAGE,
            ] {
                let error = status_error(
                    None,
                    AccountOperation::EventCreate,
                    status,
                    String::new(),
                    protocol,
                );
                assert!(
                    acknowledged(&error),
                    "{protocol:?} {status} is a server answer: {error:?}"
                );
            }
            assert!(acknowledged(&parse_error(
                AccountOperation::Discover,
                "XML parse error",
                protocol
            )));
            // A resource the server returned holding nothing of the dialect's
            // kind is read out of its answer too. Carried no attempt before.
            let missing_resource = not_found_error(AccountOperation::EventGet, "one.ics", protocol);
            assert!(acknowledged(&missing_resource), "{missing_resource:?}");
            assert_eq!(missing_resource.recovery(), &RecoveryClass::ProviderRefused);
            // The client read the returned object as the item missing.
            assert!(!missing_resource.permits_absence_inference(protocol.item_resource()));
            assert!(acknowledged(&missing_field_error(
                AccountOperation::Discover,
                "missing current-user-principal",
                protocol
            )));
            assert!(!acknowledged(&local_error(
                AccountOperation::EventCreate,
                "refused before the wire",
                protocol
            )));
            assert!(!acknowledged(&transport_error(
                AccountOperation::EventCreate,
                "token read failed",
                protocol
            )));

            let unavailable = status_error(
                None,
                AccountOperation::EventCreate,
                StatusCode::SERVICE_UNAVAILABLE,
                String::new(),
                protocol,
            );
            assert!(
                matches!(unavailable.recovery(), RecoveryClass::Retry(_)),
                "{protocol:?}: an answered 503 is retried, never reconciled: {:?}",
                unavailable.recovery()
            );
            let missing = status_error(
                None,
                AccountOperation::EventCreate,
                StatusCode::NOT_FOUND,
                String::new(),
                protocol,
            );
            assert_eq!(missing.recovery(), &RecoveryClass::ProviderRefused);
        }
    }

    /// A 404 names the dialect's own resource, so the predicate keys on it: a
    /// CardDAV-stamped not-found is not a CalDAV probe answer.
    #[test]
    fn discovery_fallback_reads_the_dialects_own_not_found() {
        let contact_missing = status_error(
            None,
            AccountOperation::Discover,
            StatusCode::NOT_FOUND,
            String::new(),
            DavProtocol::CardDav,
        );
        assert!(should_fallback_discovery(
            &contact_missing,
            DavProtocol::CardDav
        ));
        assert!(!should_fallback_discovery(
            &contact_missing,
            DavProtocol::CalDav
        ));
    }

    #[test]
    fn a_refused_filter_is_told_apart_from_a_refused_caller() {
        let cal = DavProtocol::CalDav;
        assert!(filter_unsupported(StatusCode::BAD_REQUEST, "", cal));
        assert!(filter_unsupported(StatusCode::NOT_IMPLEMENTED, "", cal));
        // A server that refuses REPORT outright will not run the filter either.
        assert!(filter_unsupported(StatusCode::METHOD_NOT_ALLOWED, "", cal));
        assert!(filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\"><C:supported-filter/></D:error>",
            cal
        ));
        assert!(filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error><C:supported-collation/></D:error>",
            cal
        ));
        assert!(filter_unsupported(
            StatusCode::FORBIDDEN,
            "<error xmlns=\"DAV:\"><valid-filter \
             xmlns=\"urn:ietf:params:xml:ns:caldav\"/></error>",
            cal
        ));
        assert!(filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\"><D:supported-report/></D:error>",
            DavProtocol::CardDav
        ));
        // A dialect condition counts only in the requesting dialect.
        assert!(!filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\" xmlns:R=\"urn:ietf:params:xml:ns:carddav\">\
             <R:supported-filter/></D:error>",
            cal
        ));
        // A bare permission refusal keeps its classification, including one
        // whose prose, or whose nested element, spells a condition's name.
        assert!(!filter_unsupported(StatusCode::FORBIDDEN, "go away", cal));
        assert!(!filter_unsupported(
            StatusCode::FORBIDDEN,
            "access denied; supported-filter is not the issue",
            cal
        ));
        assert!(!filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\"><D:need-privileges>\
             <C:supported-filter/></D:need-privileges></D:error>",
            cal
        ));
        assert!(!filter_unsupported(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\"><X:supported-filter/></D:error>",
            cal
        ));
        // A stale credential must stay a reauthorize signal.
        assert!(!filter_unsupported(StatusCode::UNAUTHORIZED, "", cal));
        assert!(!filter_unsupported(
            StatusCode::SERVICE_UNAVAILABLE,
            "<D:error><C:supported-filter/></D:error>",
            cal
        ));
    }

    #[test]
    fn a_match_limit_refusal_is_told_apart_from_a_storage_failure() {
        let limit = "<D:error xmlns:D=\"DAV:\"><D:number-of-matches-within-limits/></D:error>";
        assert!(match_limit_exceeded(StatusCode::FORBIDDEN, limit));
        assert!(match_limit_exceeded(
            StatusCode::INSUFFICIENT_STORAGE,
            limit
        ));
        // Storage conditions and a bare 507 keep their own classification.
        assert!(!match_limit_exceeded(StatusCode::INSUFFICIENT_STORAGE, ""));
        assert!(!match_limit_exceeded(
            StatusCode::INSUFFICIENT_STORAGE,
            "<D:error xmlns:D=\"DAV:\"><D:quota-not-exceeded/></D:error>"
        ));
        assert!(!match_limit_exceeded(StatusCode::FORBIDDEN, "go away"));
        assert!(!match_limit_exceeded(
            StatusCode::SERVICE_UNAVAILABLE,
            limit
        ));
        // Diagnostic text naming the condition, or the condition in a foreign
        // namespace, is not the condition.
        assert!(!match_limit_exceeded(
            StatusCode::INSUFFICIENT_STORAGE,
            "disk full (not a number-of-matches-within-limits case)"
        ));
        assert!(!match_limit_exceeded(
            StatusCode::INSUFFICIENT_STORAGE,
            "<D:error xmlns:D=\"DAV:\"><D:responsedescription>\
             number-of-matches-within-limits</D:responsedescription></D:error>"
        ));
        assert!(!match_limit_exceeded(
            StatusCode::FORBIDDEN,
            "<D:error xmlns:D=\"DAV:\" xmlns:x=\"urn:x\">\
             <x:number-of-matches-within-limits/></D:error>"
        ));
        // The generic classifier, which a lane with no fallback reads, does
        // not absorb it.
        assert!(!filter_unsupported(
            StatusCode::FORBIDDEN,
            limit,
            DavProtocol::CalDav
        ));
    }

    /// The two dialects differ in exactly the three values `DavProtocol`
    /// carries, and in nothing else.
    #[test]
    fn the_dialects_differ_only_in_resource_protocol_and_field() {
        assert_eq!(DavProtocol::CalDav.protocol(), Protocol::CalDav);
        assert_eq!(DavProtocol::CardDav.protocol(), Protocol::CardDav);
        assert_eq!(DavProtocol::CalDav.resource(), ResourceKind::Calendar);
        assert_eq!(DavProtocol::CardDav.resource(), ResourceKind::Contact);
        assert_eq!(DavProtocol::CalDav.item_resource(), ResourceKind::Event);
        assert_eq!(DavProtocol::CardDav.item_resource(), ResourceKind::Contact);
        assert_eq!(DavProtocol::CalDav.field(), "caldav");
        assert_eq!(DavProtocol::CardDav.field(), "carddav");
        assert_eq!(DavProtocol::CalDav.well_known_service(), "caldav");
        assert_eq!(DavProtocol::CardDav.well_known_service(), "carddav");
    }

    /// Migrated from both crates, which each carried it for one dialect. The
    /// loop is the point: the ladder must answer identically for both.
    #[test]
    fn status_error_maps_write_conflicts() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            for status in [
                StatusCode::CONFLICT,
                StatusCode::PRECONDITION_FAILED,
                StatusCode::LOCKED,
            ] {
                let error = status_error(
                    None,
                    AccountOperation::EventUpdate,
                    status,
                    String::new(),
                    protocol,
                );
                assert!(
                    matches!(error.kind(), AccountErrorKind::ConcurrencyConflict),
                    "{protocol:?} {status} must be a write conflict"
                );
            }
        }
    }

    /// Migrated from `bifrost-caldav`, which was the only crate still pinning
    /// the transient and quota statuses after the merge.
    #[test]
    fn status_error_maps_transient_and_quota_statuses() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            let kind = |status| {
                status_error(
                    None,
                    AccountOperation::EventUpdate,
                    status,
                    String::new(),
                    protocol,
                )
            };
            assert!(matches!(
                kind(StatusCode::TOO_MANY_REQUESTS).kind(),
                AccountErrorKind::Server(ServerErrorKind::RateLimited)
            ));
            assert!(matches!(
                kind(StatusCode::SERVICE_UNAVAILABLE).kind(),
                AccountErrorKind::Server(ServerErrorKind::Unavailable)
            ));
            assert!(matches!(
                kind(StatusCode::INSUFFICIENT_STORAGE).kind(),
                AccountErrorKind::Server(ServerErrorKind::QuotaExhausted)
            ));
        }
    }

    #[test]
    fn status_error_names_the_dialects_own_resource() {
        let calendar = status_error(
            None,
            AccountOperation::EventGet,
            StatusCode::NOT_FOUND,
            String::new(),
            DavProtocol::CalDav,
        );
        assert!(matches!(
            calendar.kind(),
            AccountErrorKind::NotFound(ResourceKind::Calendar)
        ));
        // A request addressing one event names the event, not its calendar.
        let event = item_status_error(
            None,
            AccountOperation::EventGet,
            StatusCode::NOT_FOUND,
            String::new(),
            DavProtocol::CalDav,
        );
        assert!(matches!(
            event.kind(),
            AccountErrorKind::NotFound(ResourceKind::Event)
        ));
        assert!(matches!(
            not_found_error(AccountOperation::EventGet, "one.ics", DavProtocol::CalDav).kind(),
            AccountErrorKind::NotFound(ResourceKind::Event)
        ));
        // A CalDAV item 404 is not a discovery probe answer; a collection 404 is.
        assert!(!should_fallback_discovery(&event, DavProtocol::CalDav));
        assert!(should_fallback_discovery(&calendar, DavProtocol::CalDav));
        // CardDAV is unchanged: both doors name the contact.
        assert!(matches!(
            item_status_error(
                None,
                AccountOperation::ContactGet,
                StatusCode::NOT_FOUND,
                String::new(),
                DavProtocol::CardDav,
            )
            .kind(),
            AccountErrorKind::NotFound(ResourceKind::Contact)
        ));
        let contact = status_error(
            None,
            AccountOperation::ContactGet,
            StatusCode::NOT_FOUND,
            String::new(),
            DavProtocol::CardDav,
        );
        assert!(matches!(
            contact.kind(),
            AccountErrorKind::NotFound(ResourceKind::Contact)
        ));
    }

    /// A retryable failure in one leg must never bury a reauthorization in
    /// another, whichever order the legs complete in. Migrated from the two
    /// crates' `the_worst_recovery_class_wins_whatever_the_chunk_order`, and
    /// now run against BOTH dialects rather than one.
    #[test]
    fn the_worst_recovery_class_wins_whatever_the_leg_order() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            let error = |status| {
                status_error(
                    None,
                    AccountOperation::EventSearch,
                    status,
                    "refused".to_string(),
                    protocol,
                )
            };
            let auth_first = worse_recovery(
                Some(error(StatusCode::UNAUTHORIZED)),
                error(StatusCode::SERVICE_UNAVAILABLE),
            );
            let transient_first = worse_recovery(
                Some(error(StatusCode::SERVICE_UNAVAILABLE)),
                error(StatusCode::UNAUTHORIZED),
            );

            for surviving in [auth_first, transient_first] {
                assert_eq!(
                    surviving.expect("kept").recovery(),
                    &RecoveryClass::AuthLost,
                    "{protocol:?} must keep the reauthorization signal"
                );
            }
        }
    }
}

/// Keep generic transport throttles on the same account budget as DAV statuses.
pub(crate) fn net_account_error(
    error: bifrost_net::Error,
    protocol: DavProtocol,
    operation: AccountOperation,
) -> AccountError {
    // Keep the closed dialect through classification: accepting the open
    // account protocol enum here would make a non-DAV caller a panic path.
    let policy = http_error_policy(protocol.resource());
    let ctx = bifrost_net::NetErrorContext {
        provider: None,
        protocol: protocol.protocol(),
        operation,
        scope: None,
    };
    bifrost_net::into_account_error(error, ctx, policy)
}

fn http_error_policy(resource: ResourceKind) -> bifrost_net::HttpErrorPolicy {
    bifrost_net::HttpErrorPolicy {
        status: bifrost_net::StatusPolicy {
            resource: Some(resource),
            // An Outlook user expects a locked DAV write to refresh state just
            // like a failed validator, regardless of the response body format.
            overrides: &[(423, bifrost_net::StatusOverride::ConcurrencyConflict)],
            // DAV sync-token loss is a typed body condition, not a status.
            cursor_recovery_target: None,
            claims_challenge_on_403: false,
        },
        throttle_scope: Some(bifrost_types::ThrottleScope::Account),
        throttle_budget: None,
    }
}

#[cfg(test)]
mod net_policy_tests {
    use super::*;

    #[test]
    fn shared_http_status_transport_and_dav_response_agree() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            for status in [
                413, 400, 404, 408, 409, 410, 412, 422, 423, 429, 500, 502, 503, 504, 507, 599,
            ] {
                let code = StatusCode::from_u16(status).unwrap();
                let response = status_error(
                    None,
                    AccountOperation::Discover,
                    code,
                    String::new(),
                    protocol,
                );
                let transport = net_account_error(
                    bifrost_net::Error::RetryBudgetExhausted {
                        final_response: Some(bifrost_net::FinalResponse {
                            status: code,
                            headers: http::header::HeaderMap::new(),
                            body: bytes::Bytes::new(),
                            retry_after: None,
                        }),
                        retry_after_history: vec![],
                        stop_reason: bifrost_net::RetryStopReason::AttemptBudget,
                    },
                    protocol,
                    AccountOperation::Discover,
                );
                assert_eq!(
                    response.kind(),
                    transport.kind(),
                    "{protocol:?} status {status}"
                );
                assert_eq!(
                    response.recovery(),
                    transport.recovery(),
                    "{protocol:?} status {status}"
                );
                assert_eq!(
                    response.chain().iter().next(),
                    transport.chain().iter().next(),
                    "{protocol:?} status {status}"
                );
                assert_eq!(
                    response.telemetry_fields().throttle_scope,
                    transport.telemetry_fields().throttle_scope
                );
            }
        }
    }

    #[test]
    fn generic_transport_throttle_matches_dav_status_policy() {
        for protocol in [DavProtocol::CalDav, DavProtocol::CardDav] {
            let error = net_account_error(
                bifrost_net::Error::Status {
                    code: http::StatusCode::TOO_MANY_REQUESTS,
                    headers: http::header::HeaderMap::new(),
                    body: bytes::Bytes::new(),
                    retry_after: None,
                },
                protocol,
                AccountOperation::Discover,
            );
            assert_eq!(
                error.telemetry_fields().throttle_scope,
                Some(bifrost_types::ThrottleScope::Account)
            );
        }
    }
}
