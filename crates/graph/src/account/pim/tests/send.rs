use crate::account::pim::common::graph_iso8601_utc;
use crate::account::pim::drafts::{draft_discard, draft_send};
use crate::account::pim::send::{
    DEFERRED_SEND_TIME_PROPERTY_ID, apply_send_as, decode_scheduled_send_handle,
    deferred_send_time_body, encode_scheduled_send_handle, send_as_rejection, send_message,
    send_raw_message, stamp_deferred_send_time,
};
use crate::account::{GraphAccount, PushMode};
use crate::client::{GraphClient, ScriptedRestResponse};
use crate::etag::GraphETag;
use base64::Engine;
use bifrost_types::{AccountOperation, PrincipalId, SendAs};
use bytes::Bytes;
use serde_json::{Value, json};

fn mailbox_address(value: &Value) -> Option<&str> {
    value
        .get("emailAddress")
        .and_then(|e| e.get("address"))
        .and_then(Value::as_str)
}

/// Graph's raw-MIME import is the one call whose body is not JSON, so
/// it used to build its own request straight on `AccountNet` and sat
/// outside the seam entirely. It now shares the single wire funnel:
/// the base64 octets go out verbatim under `text/plain`, and the draft
/// the import returns is what gets sent.
#[tokio::test]
async fn raw_mime_import_posts_the_base64_octets_as_text_plain() {
    let client = GraphClient::new("token");
    client.script_rest([
        ScriptedRestResponse::json(
            http::StatusCode::CREATED,
            json!({"id": "draft-1", "changeKey": "ck"}),
        ),
        ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
    ]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let raw = bytes::Bytes::from_static(b"Subject: hi\r\n\r\nbody");

    let sent = send_raw_message(account, raw.clone(), None)
        .await
        .expect("MIME import returns the draft id");
    // The pre-send draft id is not guaranteed to address the Sent copy, so it
    // is a correlation token, never a message the doors would address.
    assert_eq!(
        sent,
        bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(
            "draft-1".to_owned()
        ))
    );

    let requests = client.take_rest_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].content_type, "text/plain");
    assert_eq!(requests[0].body, None);
    assert_eq!(
        requests[0].raw_body.as_deref(),
        Some(
            base64::engine::general_purpose::STANDARD
                .encode(&raw)
                .as_bytes()
        )
    );
    assert!(requests[0].url.ends_with("/me/messages"));
    assert!(requests[1].url.ends_with("/me/messages/draft-1/send"));
    assert!(requests[1].content_type.is_empty());
    assert_eq!(requests[1].body, None);
    assert_eq!(requests[1].raw_body, None);
}

#[tokio::test]
async fn decoded_http_5xx_on_draft_send_requires_observation() {
    // A 500 already classifies as uncertain; a 501 classifies as a definite
    // refusal and is the status the submission rule changes.
    for status in [
        http::StatusCode::INTERNAL_SERVER_ERROR,
        http::StatusCode::NOT_IMPLEMENTED,
    ] {
        let client = GraphClient::new("token");
        client.script_rest([ScriptedRestResponse::json(
            status,
            json!({"error": {"code": "ErrorInternalServerError", "message": "backend error"}}),
        )]);
        let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
        let error = draft_send(account, bifrost_types::DraftHandle("draft".into()), None)
            .await
            .unwrap_err();
        let record = error.partial_commit().unwrap();
        assert_eq!(
            record.primary().effect,
            Some(bifrost_types::StepEffect::Submitted)
        );
        assert_eq!(
            record.primary().application,
            bifrost_types::Application::Uncertain
        );
        assert_eq!(
            record.plan().replay,
            bifrost_types::ReplaySafety::AfterObservation
        );
        assert_eq!(client.take_rest_requests().len(), 1);
    }
}

#[test]
fn scheduled_send_deferred_body_shape() {
    // 1970-01-01T00:00:00Z plus one day -> a stable ISO-8601 UTC value.
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400);
    let body = deferred_send_time_body(at, AccountOperation::Send).expect("representable");
    let props = body
        .get("singleValueExtendedProperties")
        .and_then(serde_json::Value::as_array)
        .expect("singleValueExtendedProperties array");
    let prop = &props[0];
    assert_eq!(
        prop.get("id").and_then(serde_json::Value::as_str),
        Some("SystemTime 0x3FEF")
    );
    assert_eq!(
        prop.get("value").and_then(serde_json::Value::as_str),
        Some("1970-01-02T00:00:00Z")
    );
}

#[test]
fn scheduled_send_capability_is_true() {
    let caps =
        crate::account::capabilities::build_capabilities(&crate::account::PushConfig::None, true);
    assert!(caps.pim_methods.scheduled_send);
}

/// `send_as` is advertised from the account's routing table, so the check
/// that matters runs through `capabilities()` on a real account rather than
/// over a hand-built snapshot.
///
/// An account with no shared mailbox can only answer a `Some(send_as)`
/// request with the `send_as_unknown_mailbox` rejection, so advertising the
/// flag there hands a consumer a path that fails every time.
#[test]
fn send_as_capability_follows_configured_shared_mailboxes() {
    use bifrost_types::Account as _;

    let client = GraphClient::new("token");
    client.script_rest([]);
    let bare = GraphAccount::new_for_tests(client, crate::account::PushMode::GraphSubscriptions);
    assert!(!bare.capabilities().pim_methods.send_as);

    let client = GraphClient::new("token");
    client.script_rest([]);
    let shared = GraphAccount::new_for_tests_with_shared(
        client,
        crate::account::PushMode::GraphSubscriptions,
        &["shared@contoso.com".to_string()],
    );
    assert!(shared.capabilities().pim_methods.send_as);
}

#[test]
fn apply_send_as_as_sets_from_and_sender() {
    let mut message = json!({});
    let send_as = SendAs::As(PrincipalId("shared@contoso.com".to_string()));
    apply_send_as(&mut message, &send_as, Some("user@contoso.com"));
    assert_eq!(
        mailbox_address(message.get("from").expect("from")),
        Some("shared@contoso.com")
    );
    assert_eq!(
        mailbox_address(message.get("sender").expect("sender")),
        Some("shared@contoso.com")
    );
}

#[test]
fn apply_send_as_on_behalf_sets_sender_to_user() {
    let mut message = json!({});
    let send_as = SendAs::OnBehalfOf(PrincipalId("shared@contoso.com".to_string()));
    apply_send_as(&mut message, &send_as, Some("user@contoso.com"));
    assert_eq!(
        mailbox_address(message.get("from").expect("from")),
        Some("shared@contoso.com")
    );
    assert_eq!(
        mailbox_address(message.get("sender").expect("sender")),
        Some("user@contoso.com")
    );
}

#[test]
fn apply_send_as_on_behalf_omits_sender_without_user_email() {
    let mut message = json!({});
    let send_as = SendAs::OnBehalfOf(PrincipalId("shared@contoso.com".to_string()));
    apply_send_as(&mut message, &send_as, None);
    assert_eq!(
        mailbox_address(message.get("from").expect("from")),
        Some("shared@contoso.com")
    );
    assert!(message.get("sender").is_none());
}

#[test]
fn apply_send_as_on_behalf_honors_explicit_from() {
    let mut message = json!({
        "from": { "emailAddress": { "address": "author@contoso.com" } }
    });
    let send_as = SendAs::OnBehalfOf(PrincipalId("shared@contoso.com".to_string()));
    apply_send_as(&mut message, &send_as, Some("user@contoso.com"));
    // Explicit author survives; only sender is stamped.
    assert_eq!(
        mailbox_address(message.get("from").expect("from")),
        Some("author@contoso.com")
    );
    assert_eq!(
        mailbox_address(message.get("sender").expect("sender")),
        Some("user@contoso.com")
    );
}

#[test]
fn apply_send_as_as_overrides_explicit_from() {
    let mut message = json!({
        "from": { "emailAddress": { "address": "author@contoso.com" } }
    });
    let send_as = SendAs::As(PrincipalId("shared@contoso.com".to_string()));
    apply_send_as(&mut message, &send_as, Some("user@contoso.com"));
    // `As` forces author == sender == mailbox.
    assert_eq!(
        mailbox_address(message.get("from").expect("from")),
        Some("shared@contoso.com")
    );
    assert_eq!(
        mailbox_address(message.get("sender").expect("sender")),
        Some("shared@contoso.com")
    );
}

#[test]
fn send_as_unknown_mailbox_is_malformed() {
    let err = send_as_rejection(true, &PrincipalId("nobody@contoso.com".to_string()));
    assert!(matches!(
        err.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert_eq!(err.operation(), Some(AccountOperation::Send));
    assert!(err.recovery().is_terminal());
    // The field pointer is the whole reason this is `InvalidArgument` and
    // not a prose `Malformed`: a consumer UI highlights the input it names,
    // and gets the same name from the only other backend that advertises
    // the capability.
    let names_the_field = err.chain().iter().any(|cause| {
        matches!(
            cause,
            bifrost_types::Cause::Request(bifrost_types::RequestCause::InvalidArgument {
                field: Some("send_as.mailbox"),
                ..
            })
        )
    });
    assert!(names_the_field, "the offending field must be named");
}

#[test]
fn scheduled_send_handle_round_trips_owning_mailbox() {
    let handle = encode_scheduled_send_handle(Some("shared@contoso.com"), "AAMkAGI2");
    let (mailbox, draft_id) = decode_scheduled_send_handle(&handle);
    assert_eq!(mailbox, Some("shared@contoso.com"));
    assert_eq!(draft_id, "AAMkAGI2");
}

#[test]
fn scheduled_send_handle_without_mailbox_is_bare_draft_id() {
    let handle = encode_scheduled_send_handle(None, "AAMkAGI2");
    assert_eq!(handle, "AAMkAGI2");
    let (mailbox, draft_id) = decode_scheduled_send_handle(&handle);
    assert_eq!(mailbox, None);
    assert_eq!(draft_id, "AAMkAGI2");
}

#[test]
fn the_deferred_send_property_is_the_pidtag_deferred_send_time_proptag() {
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let body = deferred_send_time_body(at, AccountOperation::Send).expect("representable");
    let props = body
        .get("singleValueExtendedProperties")
        .and_then(Value::as_array)
        .expect("array");
    assert_eq!(props.len(), 1);
    assert_eq!(props[0]["id"], json!(DEFERRED_SEND_TIME_PROPERTY_ID));
    // ISO-8601 UTC with a `Z`, second precision, no fraction.
    let value = props[0]["value"].as_str().expect("string value");
    assert!(value.ends_with('Z'), "{value}");
    assert!(!value.contains('.'), "{value}");
    assert_eq!(
        value,
        graph_iso8601_utc(at, AccountOperation::Send).expect("representable")
    );
}

#[test]
fn an_unrepresentable_deferred_send_time_is_refused_not_clamped() {
    // Year 10000 and beyond is outside Graph's date-time range. Clamping it to
    // the epoch would turn a far-future deferred send into an immediate one.
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(400_000_000_000);
    for operation in [AccountOperation::Send, AccountOperation::RescheduleSend] {
        let error = deferred_send_time_body(at, operation).expect_err("unrepresentable");
        assert_eq!(error.operation(), Some(operation));
        assert!(matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
        ));
    }
}

#[test]
fn send_as_on_behalf_of_keeps_an_explicit_author_but_stamps_the_sender() {
    let mut message = json!({ "from": { "emailAddress": { "address": "author@contoso.com" } } });
    apply_send_as(
        &mut message,
        &SendAs::OnBehalfOf(PrincipalId("shared@contoso.com".to_string())),
        Some("me@contoso.com"),
    );
    assert_eq!(
        message["from"]["emailAddress"]["address"],
        json!("author@contoso.com")
    );
    assert_eq!(
        message["sender"]["emailAddress"]["address"],
        json!("me@contoso.com")
    );
}

#[test]
fn send_as_on_behalf_of_fills_a_missing_author_with_the_mailbox() {
    let mut message = json!({});
    apply_send_as(
        &mut message,
        &SendAs::OnBehalfOf(PrincipalId("shared@contoso.com".to_string())),
        None,
    );
    assert_eq!(
        message["from"]["emailAddress"]["address"],
        json!("shared@contoso.com")
    );
    // Without a known user email `sender` is omitted so Graph fills it
    // from the authenticated context rather than being told wrongly.
    assert!(message.get("sender").is_none());
}

#[test]
fn send_as_overrides_any_consumer_supplied_author() {
    // `As` means author == sender == mailbox; a consumer-set `from`
    // must not survive, or the message would claim an identity the
    // send-as grant does not cover.
    let mut message = json!({ "from": { "emailAddress": { "address": "author@contoso.com" } } });
    apply_send_as(
        &mut message,
        &SendAs::As(PrincipalId("shared@contoso.com".to_string())),
        Some("me@contoso.com"),
    );
    assert_eq!(
        message["from"]["emailAddress"]["address"],
        json!("shared@contoso.com")
    );
    assert_eq!(
        message["sender"]["emailAddress"]["address"],
        json!("shared@contoso.com")
    );
}

#[tokio::test]
async fn deferred_send_stamping_evicts_only_the_owning_mailbox_after_success() {
    for owner in [None, Some("shared@contoso.com")] {
        for operation in [AccountOperation::Send, AccountOperation::DraftSend] {
            for succeeds in [true, false] {
                let client = GraphClient::new("token");
                let status = if succeeds {
                    http::StatusCode::NO_CONTENT
                } else {
                    http::StatusCode::FORBIDDEN
                };
                client.script_rest([ScriptedRestResponse::empty(status)]);
                let account = GraphAccount::new_for_tests_with_shared(
                    client.clone(),
                    PushMode::GraphSubscriptions,
                    &["shared@contoso.com".into()],
                );
                let primary_key = "draft".to_string();
                let shared_key = crate::account::foreign::qualify_with_owner(
                    Some("shared@contoso.com"),
                    "draft",
                );
                let (target, sibling) = if owner.is_some() {
                    (&shared_key, &primary_key)
                } else {
                    (&primary_key, &shared_key)
                };
                {
                    let mut cache = account.etag_index.lock();
                    for key in [&primary_key, &shared_key] {
                        cache.insert(key.clone(), GraphETag::for_tests("before"));
                    }
                }
                // Exercise the stamping seam without consulting the wall clock.
                let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
                let body = deferred_send_time_body(at, operation).expect("representable");
                let result = stamp_deferred_send_time(
                    &account,
                    owner,
                    &bifrost_types::DraftHandle("draft".into()),
                    &body,
                    operation,
                )
                .await;
                assert_eq!(result.is_ok(), succeeds);
                let mut cache = account.etag_index.lock();
                assert_eq!(
                    cache.get(target).as_deref(),
                    if succeeds { None } else { Some("W/\"before\"") },
                );
                assert_eq!(cache.get(sibling).as_deref(), Some("W/\"before\""));
                let requests = client.take_rest_requests();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].method, "PATCH");
                let prefix = account
                    .mailboxes
                    .client_for_owner(owner)
                    .unwrap()
                    .api_path_prefix();
                assert!(
                    requests[0]
                        .url
                        .ends_with(&format!("{prefix}/messages/draft"))
                );
                assert_eq!(requests[0].body.as_ref().unwrap(), &body);
            }
        }
    }
}

#[tokio::test]
async fn scheduled_send_returns_a_scheduled_send_handle() {
    let client = GraphClient::new("token");
    client.script_rest([
        ScriptedRestResponse::json(http::StatusCode::CREATED, json!({"id": "draft"})),
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "draft"})),
        ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
    ]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let mut request = bifrost_types::SendRequest::default();
    request.scheduled = Some(std::time::SystemTime::now() + std::time::Duration::from_secs(3600));
    let sent = send_message(account, request)
        .await
        .expect("scheduled send");
    assert_eq!(
        sent,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(
            encode_scheduled_send_handle(None, "draft")
        ))
    );
    let requests = client.take_rest_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].method, "PATCH");
}

/// The subject target a refused send names, as the consumer reads it.
fn failed_send_subject(error: &bifrost_types::AccountError) -> String {
    let record = error
        .partial_commit()
        .expect("the created draft is recorded");
    match &record.primary().targets.refs[0].scope {
        bifrost_types::ErrorScope::Message { id } => id.0.clone(),
        other => panic!("unexpected subject {other:?}"),
    }
}

/// A refused send-as send names its draft by an owner-qualified handle, and
/// retrying through `draft_send` re-sends that same draft through the shared
/// mailbox: no second `POST /messages`, so failures never pile up drafts.
#[tokio::test]
async fn a_refused_send_is_retried_on_its_own_draft() {
    let client = GraphClient::new("token");
    client.script_rest([
        ScriptedRestResponse::json(http::StatusCode::CREATED, json!({"id": "draft"})),
        ScriptedRestResponse::empty(http::StatusCode::FORBIDDEN),
        ScriptedRestResponse::empty(http::StatusCode::FORBIDDEN),
        ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
    ]);
    let account = GraphAccount::new_for_tests_with_shared(
        client.clone(),
        PushMode::GraphSubscriptions,
        &["shared@contoso.com".into()],
    );
    let mut request = bifrost_types::SendRequest::default();
    request.send_as = Some(SendAs::As(PrincipalId("shared@contoso.com".to_string())));
    let error = send_message(account.clone(), request)
        .await
        .expect_err("send refused");
    let handle = failed_send_subject(&error);
    assert_eq!(
        handle,
        encode_scheduled_send_handle(Some("shared@contoso.com"), "draft")
    );
    // A retry that is itself refused changed nothing, so it is the bare leaf.
    let retry = draft_send(
        account.clone(),
        bifrost_types::DraftHandle(handle.clone()),
        None,
    )
    .await
    .expect_err("retry refused");
    assert!(retry.partial_commit().is_none());
    assert_eq!(retry.operation(), Some(AccountOperation::DraftSend));
    let sent = draft_send(account.clone(), bifrost_types::DraftHandle(handle), None)
        .await
        .expect("retry sent");
    assert_eq!(
        sent,
        bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(
            "draft".to_owned()
        ))
    );
    let requests = client.take_rest_requests();
    let shared = account
        .mailboxes
        .client_for_owner(Some("shared@contoso.com"))
        .unwrap()
        .api_path_prefix()
        .clone();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].url.ends_with(&format!("{shared}/messages")));
    for request in &requests[1..] {
        assert_eq!(request.method, "POST");
        assert!(
            request
                .url
                .ends_with(&format!("{shared}/messages/draft/send"))
        );
    }
}

/// A scheduled `draft_send` stamps the deferred-send time before `/send`
/// and returns the cancel handle; a `/send` refused after the stamp records
/// that stamp and no create.
#[tokio::test]
async fn scheduled_draft_send_stamps_before_sending() {
    let at = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    let client = GraphClient::new("token");
    client.script_rest([
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "draft"})),
        ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "draft"})),
        ScriptedRestResponse::empty(http::StatusCode::FORBIDDEN),
    ]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let sent = draft_send(
        account.clone(),
        bifrost_types::DraftHandle("draft".into()),
        Some(at),
    )
    .await
    .expect("scheduled");
    assert_eq!(
        sent,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle("draft".into()))
    );
    let error = draft_send(
        account,
        bifrost_types::DraftHandle("draft".into()),
        Some(at),
    )
    .await
    .expect_err("send refused after the stamp");
    let record = error.partial_commit().expect("the stamp is recorded");
    assert_eq!(record.steps().len(), 1);
    assert_eq!(
        record.steps()[0].effect(),
        Some(bifrost_types::StepEffect::Updated)
    );
    assert_eq!(
        record.primary().effect,
        Some(bifrost_types::StepEffect::Submitted)
    );
    let methods: Vec<_> = client
        .take_rest_requests()
        .into_iter()
        .map(|r| r.method)
        .collect();
    assert_eq!(methods, ["PATCH", "POST", "PATCH", "POST"]);
}

/// A handle naming a shared mailbox the account no longer holds is refused
/// before any request, never routed to the primary mailbox.
#[tokio::test]
async fn draft_doors_refuse_an_unconfigured_owner() {
    let client = GraphClient::new("token");
    client.script_rest([]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let handle = bifrost_types::DraftHandle(encode_scheduled_send_handle(
        Some("gone@contoso.com"),
        "draft",
    ));
    assert!(
        draft_send(account.clone(), handle.clone(), None)
            .await
            .is_err()
    );
    assert!(draft_discard(account, handle).await.is_err());
    assert!(client.take_rest_requests().is_empty());
}

#[tokio::test]
async fn sending_created_drafts_evicts_the_cached_validator() {
    for raw in [true, false] {
        let client = GraphClient::new("token");
        client.script_rest([
            ScriptedRestResponse::json(http::StatusCode::CREATED, json!({"id": "draft"})),
            ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
        ]);
        let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
        account
            .etag_index
            .lock()
            .insert("draft".into(), GraphETag::for_tests("before"));
        if raw {
            send_raw_message(
                account.clone(),
                Bytes::from_static(b"Subject: test\r\n\r\nbody"),
                None,
            )
            .await
            .expect("raw send");
        } else {
            let sent = send_message(account.clone(), bifrost_types::SendRequest::default())
                .await
                .expect("structured send");
            // An immediate send has nothing to cancel: its id is a
            // correlation token, not a scheduled-send handle.
            assert_eq!(
                sent,
                bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(
                    "draft".to_owned()
                ))
            );
        }
        assert_eq!(account.etag_index.lock().get("draft"), None);
        assert_eq!(client.take_rest_requests().len(), 2);
    }
}

#[tokio::test]
async fn graph_send_create_lookup_resumes_without_recreating() {
    use bifrost_net::test_support::Canned;
    use bifrost_types::{Application, DraftHandle, ReplaySafety, StepEffect, TransmissionState};
    use http::StatusCode;

    let response = |status, body: &'static [u8]| Canned::Response {
        status,
        headers: Default::default(),
        body: Bytes::from_static(body),
    };
    for (create, application) in [
        (
            response(StatusCode::CREATED, br#"{"id":""}"#),
            Application::NotApplicable,
        ),
        (
            response(StatusCode::CREATED, b"unreadable"),
            Application::Uncertain,
        ),
        (
            response(StatusCode::NOT_IMPLEMENTED, b""),
            Application::Uncertain,
        ),
        (
            Canned::Error(bifrost_net::Error::Network {
                message: "response lost".into(),
                transmission_state: TransmissionState::InFlight,
                source: None,
            }),
            Application::Uncertain,
        ),
    ] {
        let client = GraphClient::new("token");
        client.script_wire([create], bifrost_net::RetryPolicy::disabled());
        client.script_rest([
            ScriptedRestResponse::json(StatusCode::OK, json!({"value": []})),
            ScriptedRestResponse::json(
                StatusCode::OK,
                json!({"value": [{"id": "draft"}, {"id": "other"}]}),
            ),
            ScriptedRestResponse::json(StatusCode::OK, json!({"value": [{"id": "draft"}]})),
            draft_state(true, "9", Some("drafts-id")),
            ScriptedRestResponse::json(StatusCode::OK, json!({"id": "trash-id"})),
            draft_state(true, "9", Some("drafts-id")),
            ScriptedRestResponse::empty(StatusCode::ACCEPTED),
        ]);
        let mailbox = "shared@contoso.com";
        let account = GraphAccount::new_for_tests_with_shared(
            client.clone(),
            PushMode::GraphSubscriptions,
            &[mailbox.into()],
        );
        let mut request = bifrost_types::SendRequest::default();
        request.send_as = Some(SendAs::As(PrincipalId(mailbox.into())));
        let error = send_message(account.clone(), request).await.unwrap_err();
        let record = error.partial_commit().unwrap();
        assert_eq!(record.primary().application, application);
        if application == Application::Uncertain {
            assert_eq!(record.primary().effect, Some(StepEffect::Created));
            assert_ne!(record.plan().replay, ReplaySafety::Safe);
        } else {
            assert_eq!(record.steps()[0].effect(), Some(StepEffect::Created));
            assert_eq!(record.plan().replay, ReplaySafety::Never);
        }
        let handle = failed_send_subject(&error);
        let (owner, lookup) = decode_scheduled_send_handle(&handle);
        assert_eq!(owner, Some(mailbox));

        for _ in 0..2 {
            assert!(
                draft_send(account.clone(), DraftHandle(handle.clone()), None)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            draft_send(account.clone(), DraftHandle(handle.clone()), None)
                .await
                .unwrap(),
            bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(
                "draft".into()
            ))
        );

        let requests = client.take_rest_requests();
        let prefix = account
            .mailboxes
            .client_for_owner(Some(mailbox))
            .unwrap()
            .api_path_prefix();
        assert_eq!(requests.len(), 8);
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].url.ends_with(&format!("{prefix}/messages")));
        let body = requests[0].body.as_ref().unwrap();
        let marker = &body["singleValueExtendedProperties"][0];
        let marker_id = marker["id"].as_str().unwrap();
        let token = marker["value"].as_str().unwrap();
        assert_eq!(lookup, format!("send-draft:{token}"));
        for request in &requests[1..4] {
            assert_eq!(request.method, "GET");
            let url = url::Url::parse(&request.url).unwrap();
            assert!(url.path().ends_with(&format!("{prefix}/messages")));
            let filter = url
                .query_pairs()
                .find(|(key, _)| key == "$filter")
                .unwrap()
                .1;
            assert!(filter.contains(&format!("ep/id eq '{marker_id}' and ep/value eq '{token}'")));
        }
        assert_eq!(requests[7].method, "POST");
        assert!(
            requests[7]
                .url
                .ends_with(&format!("{prefix}/messages/draft/send"))
        );
    }
}

/// The lookup handle a send names its draft by when Graph returned no id.
fn lookup_handle(owner: Option<&str>) -> bifrost_types::DraftHandle {
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7_u8; 16]);
    bifrost_types::DraftHandle(encode_scheduled_send_handle(
        owner,
        &format!("send-draft:{token}"),
    ))
}

fn draft_state(is_draft: bool, flags: &str, folder: Option<&str>) -> ScriptedRestResponse {
    let mut state = json!({
        "id": "draft",
        "isDraft": is_draft,
        "singleValueExtendedProperties": [{"id": "Integer 0xe07", "value": flags}],
    });
    if let Some(folder) = folder {
        state["parentFolderId"] = json!(folder);
    }
    ScriptedRestResponse::json(http::StatusCode::OK, state)
}

/// The answers of a lookup that finds `draft` in the given state, read again
/// after the Trash id.
fn lookup_answers(is_draft: bool, flags: &str, folder: Option<&str>) -> Vec<ScriptedRestResponse> {
    vec![
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"value": [{"id": "draft"}]})),
        draft_state(is_draft, flags, folder),
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "trash-id"})),
        draft_state(is_draft, flags, folder),
    ]
}

/// Run one draft door, `Ok` with the handle an update answers.
async fn draft_door(
    account: GraphAccount,
    operation: AccountOperation,
    draft: bifrost_types::DraftHandle,
) -> Result<Option<bifrost_types::DraftHandle>, bifrost_types::AccountError> {
    use bifrost_types::Account as _;

    match operation {
        AccountOperation::DraftUpdate => {
            let mut patch = bifrost_types::DraftPatch::default();
            patch.subject = Some(Some("Corrected".into()));
            let updated = account.draft_update(draft, patch.into()).await?;
            Ok(updated.draft.id().cloned())
        }
        AccountOperation::DraftDiscard => draft_discard(account, draft).await.map(|()| None),
        _ => draft_send(account, draft, None).await.map(|_| None),
    }
}

/// Exchange keeps a queued message a draft, and a withdrawn one keeps its
/// token in Deleted Items, possibly still flagged as submitted. No draft door
/// writes to either by the token, and a discard does not by the native id
/// either. Discarding one that is already in Deleted Items is done.
#[tokio::test]
async fn a_checked_draft_door_never_writes_to_a_queued_or_discarded_message() {
    use bifrost_types::{AccountErrorKind, UnsupportedReason};

    for (operation, looked_up) in [
        (AccountOperation::DraftUpdate, true),
        (AccountOperation::DraftDiscard, true),
        (AccountOperation::DraftDiscard, false),
        (AccountOperation::DraftSend, true),
    ] {
        for (is_draft, flags, folder) in [
            (true, "1037", Some("drafts-id")),
            (true, "1033", Some("trash-id")),
            (true, "1037", Some("trash-id")),
            (false, "1", Some("sent-id")),
            (true, "1033", None),
            (true, "1033", Some(" ")),
            (false, "1", None),
        ] {
            let client = GraphClient::new("token");
            let skip = usize::from(!looked_up);
            client.script_rest(
                lookup_answers(is_draft, flags, folder)
                    .into_iter()
                    .skip(skip),
            );
            let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
            let handle = if looked_up {
                lookup_handle(None)
            } else {
                bifrost_types::DraftHandle("draft".into())
            };
            let result = draft_door(account, operation, handle).await;
            let label = format!("{operation:?} {looked_up} {is_draft} {flags} {folder:?}");
            if operation == AccountOperation::DraftDiscard && folder == Some("trash-id") {
                result.expect(&label);
            } else {
                let error = result.expect_err(&label);
                assert_eq!(error.operation(), Some(operation), "{label}");
                assert_eq!(
                    error.scope(),
                    Some(&bifrost_types::ErrorScope::Message {
                        id: bifrost_types::ObjectId("draft".into())
                    }),
                    "{label}"
                );
                // A draft that has moved on is the caller's stale handle. Only
                // an answer that cannot be judged is the server's fault.
                if folder.is_some_and(|folder| !folder.trim().is_empty()) {
                    assert!(
                        matches!(error.kind(), AccountErrorKind::Unsupported(_)),
                        "{label}"
                    );
                    assert_eq!(
                        error.unsupported_reason(),
                        Some(UnsupportedReason::RequestShape),
                        "{label}"
                    );
                } else {
                    assert!(
                        matches!(error.kind(), AccountErrorKind::Protocol(_)),
                        "{label}"
                    );
                }
            }
            let requests = client.take_rest_requests();
            assert!(!requests.is_empty(), "{label}");
            assert!(
                requests.iter().all(|request| request.method == "GET"),
                "{label}"
            );
        }
    }
}

/// A message scheduled while the Trash id is looked up is not deleted.
#[tokio::test]
async fn a_discard_judges_the_state_read_after_the_trash_lookup() {
    let client = GraphClient::new("token");
    client.script_rest([
        draft_state(true, "9", Some("drafts-id")),
        ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "trash-id"})),
        draft_state(true, "1037", Some("drafts-id")),
    ]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let error = draft_discard(account, bifrost_types::DraftHandle("draft".into()))
        .await
        .expect_err("queued meanwhile");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::RequestShape)
    );
    let requests = client.take_rest_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method == "GET"));
    assert!(requests[2].url.contains("/me/messages/draft?"));
}

/// A draft deleted or sent elsewhere is discarded already, whether the state
/// read or the DELETE finds it gone. A refusal, or a 404 of the Trash folder,
/// says nothing about the draft.
#[tokio::test]
async fn discarding_a_draft_that_is_gone_is_done() {
    use bifrost_types::{AccessErrorKind, AccountErrorKind};

    let mailbox = "shared@contoso.com";
    let qualified = encode_scheduled_send_handle(Some(mailbox), "draft");
    let refused = |status, code: &str| {
        ScriptedRestResponse::json(status, json!({"error": {"code": code, "message": "no"}}))
    };
    let gone = || refused(http::StatusCode::NOT_FOUND, "ErrorItemNotFound");
    let denied = || refused(http::StatusCode::NOT_FOUND, "ErrorAccessDenied");
    let open = || draft_state(true, "9", Some("drafts-id"));
    let trash = || ScriptedRestResponse::json(http::StatusCode::OK, json!({"id": "trash-id"}));
    let is_denied = |error: &bifrost_types::AccountError| {
        matches!(
            error.kind(),
            AccountErrorKind::Authorization(AccessErrorKind::PermissionDenied)
        )
    };
    let is_missing =
        |error: &bifrost_types::AccountError| matches!(error.kind(), AccountErrorKind::NotFound(_));

    // A token query that answers 404 found nothing out about the draft.
    let client = GraphClient::new("token");
    client.script_rest([gone()]);
    let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
    let error = draft_discard(account, lookup_handle(None))
        .await
        .expect_err("the lookup failed");
    assert!(is_missing(&error));
    assert_eq!(client.take_rest_requests().len(), 1);

    for (script, failure) in [
        (vec![gone()], None),
        (vec![open(), trash(), gone()], None),
        (vec![open(), trash(), open(), gone()], None),
        (vec![denied()], Some("denied")),
        (vec![open(), gone()], Some("missing")),
        (vec![open(), trash(), open(), denied()], Some("denied")),
    ] {
        let done = failure.is_none();
        for looked_up in [false, true] {
            let mut answers = script.clone();
            if looked_up {
                answers.insert(0, lookup_answers(true, "9", None).swap_remove(0));
            }
            let expected = answers.len();
            let client = GraphClient::new("token");
            client.script_rest(answers);
            let account = GraphAccount::new_for_tests_with_shared(
                client.clone(),
                PushMode::GraphSubscriptions,
                &[mailbox.into()],
            );
            {
                let mut cache = account.etag_index.lock();
                cache.insert(qualified.clone(), GraphETag::for_tests("before"));
                cache.insert("draft".into(), GraphETag::for_tests("primary"));
            }
            let handle = if looked_up {
                lookup_handle(Some(mailbox))
            } else {
                bifrost_types::DraftHandle(qualified.clone())
            };
            let result = draft_discard(account.clone(), handle).await;
            let label = format!("{expected} requests, lookup {looked_up}");
            match (failure, &result) {
                (None, Ok(())) => {}
                (Some("denied"), Err(error)) => assert!(is_denied(error), "{label}"),
                (Some(_), Err(error)) => assert!(is_missing(error), "{label}"),
                _ => panic!("{label}: {result:?}"),
            }
            let mut cache = account.etag_index.lock();
            assert_eq!(cache.get(&qualified).is_none(), done, "{label}");
            assert!(cache.get("draft").is_some(), "{label}");
            assert_eq!(client.take_rest_requests().len(), expected, "{label}");
        }
    }
}

/// A user whose send failed can correct or delete that draft, not only send
/// it again. An update answers the draft's own handle, and a lookup that
/// finds nothing is an error, never a draft that is gone.
#[tokio::test]
async fn a_lookup_handle_is_resolved_for_an_update_and_a_discard() {
    let mailbox = "shared@contoso.com";
    let native = bifrost_types::DraftHandle(encode_scheduled_send_handle(Some(mailbox), "draft"));
    for (operation, method) in [
        (AccountOperation::DraftUpdate, "PATCH"),
        (AccountOperation::DraftDiscard, "DELETE"),
    ] {
        let client = GraphClient::new("token");
        let mut script = vec![ScriptedRestResponse::json(
            http::StatusCode::OK,
            json!({"value": []}),
        )];
        script.extend(lookup_answers(true, "9", Some("drafts-id")));
        script.extend([
            ScriptedRestResponse::empty(http::StatusCode::NO_CONTENT),
            ScriptedRestResponse::empty(http::StatusCode::NO_CONTENT),
        ]);
        client.script_rest(script);
        let account = GraphAccount::new_for_tests_with_shared(
            client.clone(),
            PushMode::GraphSubscriptions,
            &[mailbox.into()],
        );
        account
            .etag_index
            .lock()
            .insert(native.0.clone(), GraphETag::for_tests("before"));

        let handle = lookup_handle(Some(mailbox));
        let missed = draft_door(account.clone(), operation, handle.clone())
            .await
            .expect_err("no draft is visible yet");
        assert_eq!(missed.operation(), Some(operation));
        assert_eq!(
            missed.scope(),
            Some(&bifrost_types::ErrorScope::Message {
                id: bifrost_types::ObjectId(handle.0.clone())
            })
        );

        let answered = draft_door(account.clone(), operation, handle)
            .await
            .expect("resolved");
        assert_eq!(account.etag_index.lock().get(&native.0), None);
        // The handle an update answers goes straight to the draft.
        if let Some(answered) = answered {
            assert_eq!(answered, native);
            draft_door(account.clone(), operation, answered)
                .await
                .expect("by native id");
        }

        let requests = client.take_rest_requests();
        let prefix = account
            .mailboxes
            .client_for_owner(Some(mailbox))
            .unwrap()
            .api_path_prefix();
        assert!(requests[..5].iter().all(|request| request.method == "GET"));
        let writes = if operation == AccountOperation::DraftUpdate {
            2
        } else {
            1
        };
        assert_eq!(requests.len(), 5 + writes);
        for request in &requests[5..] {
            assert_eq!(request.method, method);
            assert!(request.url.ends_with(&format!("{prefix}/messages/draft")));
        }
    }
}

/// A complete answer that lists nothing says the draft is not visible yet, so
/// the same call can be made again. An answer the client cannot read one draft
/// from stays a broken contract. No door goes past the lookup on either.
#[tokio::test]
async fn a_lookup_that_lists_nothing_can_be_retried() {
    use bifrost_types::{AccountErrorKind, ProtocolErrorKind, RecoveryClass, RetryDisposition};

    let mailbox = "shared@contoso.com";
    let next = "https://graph.microsoft.com/v1.0/next";
    for (answer, retried) in [
        (json!({"value": []}), true),
        (json!({"value": [], "@odata.nextLink": next}), false),
        (json!({"value": [{"id": "one"}, {"id": "two"}]}), false),
        (
            json!({"value": [{"id": "one"}], "@odata.nextLink": next}),
            false,
        ),
        (json!({"value": [{"id": " "}]}), false),
    ] {
        for operation in [
            AccountOperation::DraftSend,
            AccountOperation::DraftUpdate,
            AccountOperation::DraftDiscard,
        ] {
            let client = GraphClient::new("token");
            client.script_rest([ScriptedRestResponse::json(
                http::StatusCode::OK,
                answer.clone(),
            )]);
            let account = GraphAccount::new_for_tests_with_shared(
                client.clone(),
                PushMode::GraphSubscriptions,
                &[mailbox.into()],
            );
            let handle = lookup_handle(Some(mailbox));
            let error = draft_door(account, operation, handle.clone())
                .await
                .expect_err("no one draft was found");
            let label = format!("{operation:?} {answer}");
            if retried {
                assert_eq!(
                    error.kind(),
                    &AccountErrorKind::ConcurrencyConflict,
                    "{label}"
                );
                assert!(
                    matches!(
                        error.recovery(),
                        RecoveryClass::Retry(advice)
                            if advice.disposition == RetryDisposition::AfterStateRefresh
                    ),
                    "{label}"
                );
                assert_eq!(error.user_safe_text().count(), 1, "{label}");
            } else {
                assert_eq!(
                    error.kind(),
                    &AccountErrorKind::Protocol(ProtocolErrorKind::ContractViolation),
                    "{label}"
                );
            }
            assert_eq!(error.operation(), Some(operation), "{label}");
            assert_eq!(
                error.scope(),
                Some(&bifrost_types::ErrorScope::Message {
                    id: bifrost_types::ObjectId(handle.0)
                }),
                "{label}"
            );
            assert!(error.partial_commit().is_none(), "{label}");
            assert_eq!(client.take_rest_requests().len(), 1, "{label}");
        }
    }
}

#[tokio::test]
async fn structured_send_identity_respects_from_and_shared_mailbox() {
    let mailbox = "shared@contoso.com";
    for (send_as, from, expected) in [
        (None, None, "identity@contoso.com"),
        (None, Some("author@contoso.com"), "author@contoso.com"),
        (
            Some(SendAs::As(PrincipalId(mailbox.into()))),
            Some("author@contoso.com"),
            mailbox,
        ),
        (
            Some(SendAs::OnBehalfOf(PrincipalId(mailbox.into()))),
            None,
            mailbox,
        ),
        (
            Some(SendAs::OnBehalfOf(PrincipalId(mailbox.into()))),
            Some("author@contoso.com"),
            "author@contoso.com",
        ),
    ] {
        let client = GraphClient::new("token");
        client.script_rest([
            ScriptedRestResponse::json(http::StatusCode::CREATED, json!({"id": "draft"})),
            ScriptedRestResponse::empty(http::StatusCode::ACCEPTED),
        ]);
        let account = GraphAccount::new_for_tests_with_shared(
            client.clone(),
            PushMode::GraphSubscriptions,
            &[mailbox.into()],
        );
        let mut request = bifrost_types::SendRequest::default();
        request.identity = Some(bifrost_types::IdentityId("identity@contoso.com".into()));
        request.from = from.map(bifrost_types::Address::bare);
        request.send_as = send_as;
        send_message(account, request).await.unwrap();
        let requests = client.take_rest_requests();
        assert_eq!(
            mailbox_address(&requests[0].body.as_ref().unwrap()["from"]),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn raw_mime_import_reports_unidentified_creation() {
    use bifrost_net::test_support::Canned;
    use bifrost_types::{Application, ReplaySafety, StepEffect, StepReplay, TransmissionState};
    use http::StatusCode;

    let response = |status, body: &'static [u8]| Canned::Response {
        status,
        headers: Default::default(),
        body: Bytes::from_static(body),
    };
    for (answer, expected) in [
        (
            response(StatusCode::CREATED, br#"{"id":""}"#),
            Application::NotApplicable,
        ),
        (
            response(StatusCode::CREATED, b"unreadable"),
            Application::Uncertain,
        ),
        (
            response(StatusCode::SERVICE_UNAVAILABLE, b""),
            Application::Uncertain,
        ),
        (
            Canned::Error(bifrost_net::Error::Network {
                message: "response lost".into(),
                transmission_state: TransmissionState::InFlight,
                source: None,
            }),
            Application::Uncertain,
        ),
        (
            response(StatusCode::BAD_REQUEST, b""),
            Application::NotApplied,
        ),
    ] {
        let client = GraphClient::new("token");
        client.script_wire([answer], bifrost_net::RetryPolicy::disabled());
        let account = GraphAccount::new_for_tests(client.clone(), PushMode::GraphSubscriptions);
        let error = send_raw_message(
            account,
            Bytes::from_static(b"Subject: test\r\n\r\nbody"),
            None,
        )
        .await
        .unwrap_err();
        match expected {
            Application::NotApplied => assert!(error.partial_commit().is_none()),
            Application::NotApplicable => {
                let record = error.partial_commit().unwrap();
                assert_eq!(record.primary().effect, None);
                let created = &record.steps()[0];
                assert_eq!(created.effect(), Some(StepEffect::Created));
                assert_eq!(created.replay(), StepReplay::Blocking);
                assert_eq!(record.plan().replay, ReplaySafety::Never);
            }
            _ => {
                let record = error.partial_commit().unwrap();
                assert_eq!(record.primary().application, Application::Uncertain);
                assert_eq!(record.primary().effect, Some(StepEffect::Created));
                assert!(!record.primary().targets.complete);
                assert_ne!(record.plan().replay, ReplaySafety::Safe);
            }
        }
        assert_eq!(client.take_rest_requests().len(), 1);
    }
}
