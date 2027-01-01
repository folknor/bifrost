use crate::account::{GraphAccount, PushMode};
use crate::client::{GraphClient, Resource};
use bifrost_net::test_support::{Canned, canned};
use bifrost_types::{AccountOperation, ContainerId};

fn dropped() -> Canned {
    Canned::Error(bifrost_net::Error::Network {
        message: "lost".into(),
        transmission_state: bifrost_types::TransmissionState::InFlight,
        source: None,
    })
}
fn policy() -> bifrost_net::RetryPolicy {
    let mut policy = bifrost_net::RetryPolicy::default();
    policy.max_attempts = 2;
    policy.initial_backoff = std::time::Duration::ZERO;
    policy.max_backoff = std::time::Duration::ZERO;
    policy
}
#[tokio::test]
async fn graph_unconditional_absolute_patch_replays_after_a_drop() {
    let client = GraphClient::new("token");
    client.script_wire(
        [dropped(), canned(http::StatusCode::NO_CONTENT, b"")],
        policy(),
    );
    let account =
        GraphAccount::new_for_tests_with_shared(client.clone(), PushMode::GraphSubscriptions, &[]);
    crate::account::pim::containers::container_rename(
        account,
        ContainerId("f1".into()),
        "new".into(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(client.rest_requests().len(), 2);
}
#[tokio::test]
async fn graph_unabsorbed_delete_is_not_replayed() {
    let client = GraphClient::new("token");
    client.script_wire(
        [dropped(), canned(http::StatusCode::NO_CONTENT, b"")],
        policy(),
    );
    let account =
        GraphAccount::new_for_tests_with_shared(client.clone(), PushMode::GraphSubscriptions, &[]);
    let error =
        crate::account::pim::containers::container_delete(account, ContainerId("f1".into()))
            .await
            .unwrap_err();
    assert!(error.recovery().requires_reconciliation());
    assert_eq!(client.rest_requests().len(), 1);
}
/// A draft write whose answer was lost goes out once: another client may
/// have saved the draft since, and a second write would erase that.
#[tokio::test]
async fn a_draft_write_is_not_replayed_after_a_drop() {
    use bifrost_types::{Application, ReplaySafety};

    let landed = || canned(http::StatusCode::NO_CONTENT, b"");
    for (subject, replies, sent, replay) in [
        (
            true,
            vec![dropped(), landed()],
            1,
            ReplaySafety::AfterObservation,
        ),
        (
            true,
            vec![landed(), dropped(), landed()],
            2,
            ReplaySafety::Never,
        ),
        (
            false,
            vec![dropped(), landed()],
            1,
            ReplaySafety::AfterObservation,
        ),
    ] {
        let client = GraphClient::new("token");
        client.script_wire(replies, policy());
        let account = GraphAccount::new_for_tests_with_shared(
            client.clone(),
            PushMode::GraphSubscriptions,
            &[],
        );
        account
            .etag_index
            .lock()
            .insert("draft".into(), crate::etag::GraphETag::for_tests("before"));
        let mut patch = bifrost_types::DraftPatch::default();
        patch.in_reply_to = Some(None);
        patch.subject = subject.then(|| Some("Updated".into()));
        let error = crate::account::pim::draft_update(
            account.clone(),
            bifrost_types::DraftHandle("draft".into()),
            patch,
        )
        .await
        .unwrap_err();
        assert_eq!(client.rest_requests().len(), sent);
        assert_eq!(account.etag_index.lock().get("draft"), None);
        assert!(error.recovery().requires_reconciliation(), "{error:?}");
        let record = error.partial_commit().expect("the lost write is recorded");
        assert_eq!(record.primary().application, Application::Uncertain);
        assert_eq!(record.steps().len(), sent - 1);
        assert_eq!(record.plan().replay, replay);
    }
}
#[tokio::test]
async fn graph_read_batch_replays_and_mutation_batch_does_not() {
    for replay in [
        bifrost_net::ReplayPolicy::Idempotent,
        bifrost_net::ReplayPolicy::Never,
    ] {
        let client = GraphClient::new("token");
        client.script_wire(
            [
                dropped(),
                canned(http::StatusCode::OK, br#"{"responses":[]}"#),
            ],
            policy(),
        );
        let result = client
            .post_batch(
                Resource::Outlook,
                &crate::types::BatchRequest { requests: vec![] },
                replay,
            )
            .await;
        assert_eq!(
            result.is_ok(),
            replay == bifrost_net::ReplayPolicy::Idempotent
        );
        assert_eq!(
            client.rest_requests().len(),
            if replay == bifrost_net::ReplayPolicy::Idempotent {
                2
            } else {
                1
            }
        );
    }
}
async fn event_patch(conditional: bool) {
    let client = GraphClient::new("token");
    client.script_wire(
        [
            canned(http::StatusCode::OK, br#"{"id":"e1","subject":"old"}"#),
            dropped(),
            canned(http::StatusCode::NO_CONTENT, b""),
        ],
        policy(),
    );
    let account =
        GraphAccount::new_for_tests_with_shared(client.clone(), PushMode::GraphSubscriptions, &[]);
    let patch = bifrost_types::EventPatch {
        title: Some(Some("new".into())),
        expected_version: conditional.then(|| {
            bifrost_types::ServerVersion::etag(
                bifrost_types::Protocol::Graph,
                bifrost_types::ObjectType::CalendarEvent,
                "\"v1\"",
            )
        }),
        ..Default::default()
    };
    let error = crate::account::calendar::update(
        account,
        bifrost_types::EventId("calendar::e1".into()),
        patch,
    )
    .await
    .unwrap_err();
    assert_eq!(error.operation(), Some(AccountOperation::EventUpdate));
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Reconcile(a) if a.guidance.actions == [bifrost_types::ReconcileAction::CheckTarget]),
        "{error:?}"
    );
    assert_eq!(
        client
            .rest_requests()
            .iter()
            .filter(|r| r.method == http::Method::PATCH)
            .count(),
        1
    );
}
#[tokio::test]
async fn graph_if_match_patch_reconciles_after_a_drop() {
    event_patch(true).await;
}
#[tokio::test]
async fn graph_unconditional_event_patch_is_not_replayed() {
    event_patch(false).await;
}
