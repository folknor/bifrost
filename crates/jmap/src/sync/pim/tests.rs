use super::body::*;
use super::containers::*;
use super::mail_mutation::*;
use super::message::*;
use super::search::*;
use super::settings::*;
use super::submission::*;
use super::*;
use crate::email::{BodyProperty, Email, EmailBodyPart, EmailId};
use crate::mailbox::Mailbox;
use crate::sync::state_cache;
use crate::sync::state_cache::StateMap;
use bifrost_types::{
    AccountError, AccountOperation, Application, AttachmentSource, BlobCapabilities, BlobEncoding,
    BlobHandle, BlobId, CompensationOutcome, ContainerId, ContainerKind, ContainerNamespace,
    ErrorScope, Importance, MailboxId, MembershipScope, MessageAttachment, MutationTarget,
    ObjectId, PrincipalId, SearchFilter, SearchRequest, StagingAction, StagingOutcome, StepEffect,
    StepReplay, ThreadId, VacationConfig,
};
use bytes::Bytes;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

fn attachment_account(max: Option<usize>) -> MailAccount {
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    let core = session["capabilities"]["urn:ietf:params:jmap:core"]
        .as_object_mut()
        .expect("core object");
    if let Some(max) = max {
        core.insert("maxSizeUpload".to_string(), serde_json::json!(max));
    } else {
        core.remove("maxSizeUpload");
    }
    let client = crate::client::Client::with_transport(
        SendTransport::new(false, false, false, false),
        serde_json::from_value(session).expect("session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    crate::sync::registry::Slot::new(client, "primary")
}

#[tokio::test]
async fn attachment_upload_stops_polling_at_the_first_oversize_chunk() {
    for chunks in [vec!["four"], vec!["ab", "cd"]] {
        let prefix = futures::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok(Bytes::from_static(chunk.as_bytes()))),
        );
        let tail =
            futures::stream::poll_fn(|_| panic!("oversize upload must not poll another chunk"));
        let error = attachment_upload(
            attachment_account(Some(3)),
            Box::pin(prefix.chain(tail)),
            "text/plain".to_string(),
        )
        .await
        .expect_err("oversize stream is refused before it is drained");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::Request(
                bifrost_types::RequestErrorKind::PayloadTooLarge,
            ),
        );
    }
}

#[tokio::test]
async fn attachment_upload_requires_the_limit_before_polling_input() {
    let input =
        futures::stream::poll_fn(|_| panic!("invalid session must not poll the caller's input"));
    let error = attachment_upload(
        attachment_account(None),
        Box::pin(input),
        "text/plain".to_string(),
    )
    .await
    .expect_err("missing upload limit is a session contract violation");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::ContractViolation,
        ),
    );
}

#[tokio::test]
async fn attachment_upload_accepts_the_exact_limit_and_empty_zero_limit() {
    for (max, chunks) in [(4, vec!["ab", "cd"]), (0, vec![])] {
        let input = futures::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok(Bytes::from_static(chunk.as_bytes()))),
        );
        attachment_upload(
            attachment_account(Some(max)),
            Box::pin(input),
            "text/plain".to_string(),
        )
        .await
        .expect("upload within the advertised limit succeeds");
    }
}

/// An id of the `primary` test account as every door mints it.
fn pq(native: &str) -> String {
    super::super::foreign::encode_object("primary", native)
}

fn mailbox_json(id: &str, parent: Option<&str>, rights: serde_json::Value) -> Mailbox {
    let mut value = serde_json::json!({
        "id": id,
        "name": "Reports",
        "myRights": rights,
        "isSubscribed": true,
    });
    if let Some(parent) = parent {
        value["parentId"] = serde_json::Value::String(parent.to_string());
    }
    serde_json::from_value(value).expect("mailbox deserializes")
}

/// Answers one `Mailbox/get` with two shared mailboxes: one that
/// reports `myRights`, one that omits it.
#[derive(Clone)]
struct RightsTransport(&'static str);

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for RightsTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value =
            serde_json::from_slice(&body).expect("the client emits JSON");
        let call = &request["methodCalls"][0];
        if call[0] == "Principal/get" {
            assert_eq!(call[1]["accountId"], "directory");
            assert_eq!(call[1]["ids"], serde_json::json!(["p-owner"]));
            return Ok(Bytes::from(
                serde_json::json!({
                    "sessionState": "session-1",
                    "methodResponses": [["Principal/get", {
                        "accountId": "directory", "state": "p1",
                        "list": [{"id": self.0, "email": "owner@example.test"}],
                        "notFound": []
                    }, call[2]]]
                })
                .to_string(),
            ));
        }
        assert_eq!(call[0], "Mailbox/get");
        let call_id = call[2].clone();
        let response = serde_json::json!({
            "sessionState": "session-1",
            "methodResponses": [[
                "Mailbox/get",
                {
                    "accountId": call[1]["accountId"],
                    "state": "s1",
                    "list": [
                        {
                            "id": "mbx-rights",
                            "name": "Reports",
                            "isSubscribed": true,
                            "myRights": {
                                "mayReadItems": true, "mayAddItems": false,
                                "mayRemoveItems": false, "maySetSeen": true,
                                "maySetKeywords": false, "mayCreateChild": false,
                                "mayRename": false, "mayDelete": false,
                                "maySubmit": false
                            }
                        },
                        {
                            "id": "mbx-bare",
                            "name": "Silent",
                            "isSubscribed": true
                        }
                    ],
                    "notFound": []
                },
                call_id
            ]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

/// Answers every `*/set` call with neither a success nor an error entry
/// for any id: the omission an RFC 8620 server must not produce, but one
/// that does not prove the write failed. `created`, when set, is the
/// `created` map every answer carries instead.
#[derive(Clone, Default)]
struct OmittingSetTransport {
    created: Option<serde_json::Value>,
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for OmittingSetTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value =
            serde_json::from_slice(&body).expect("the client emits JSON");
        let call = &request["methodCalls"][0];
        let method = call[0].as_str().expect("method name").to_string();
        if method == "Email/get" {
            // `draft_discard` reads its draft before the destroy.
            let response = serde_json::json!({
                "sessionState": "session-1",
                "methodResponses": [[method, {
                    "accountId": call[1]["accountId"].clone(),
                    "state": "s1",
                    "list": call[1]["ids"].as_array().unwrap().iter()
                        .map(|id| serde_json::json!({"id": id, "keywords": {"$draft": true}}))
                        .collect::<Vec<_>>(),
                    "notFound": []
                }, call[2].clone()]]
            });
            return Ok(bytes::Bytes::from(response.to_string()));
        }
        if method == "EmailSubmission/get" {
            // A cancel's held-Email read: refused, so the cancel goes on
            // as the plain withdrawal this double answers.
            let response = serde_json::json!({
                "sessionState": "session-1",
                "methodResponses": [["error", {"type": "forbidden"}, call[2].clone()]]
            });
            return Ok(bytes::Bytes::from(response.to_string()));
        }
        assert!(method.ends_with("/set"), "unexpected {method}");
        let mut answer =
            serde_json::json!({"accountId": "primary", "oldState": "s1", "newState": "s2"});
        answer["accountId"] = call[1]["accountId"].clone();
        if call[1]["accountId"] == "shared" {
            assert_eq!(call[1]["create"]["c0"]["parentId"], "parent");
        }
        if let Some(created) = &self.created {
            answer["created"] = created.clone();
        }
        let response = serde_json::json!({
            "sessionState": "session-1",
            "methodResponses": [[method, answer, call[2].clone()]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

#[tokio::test]
async fn settings_changes_require_an_answer_for_the_requested_id() {
    for identity in [true, false] {
        let client = crate::client::Client::with_transport(
            OmittingSetTransport::default(),
            search_session(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        let result = if identity {
            let account = SubmissionAccount::new(client, "primary");
            let mut patch = bifrost_types::IdentityPatch::default();
            patch.name = Some("Renamed".into());
            identity_update(
                Some(account),
                bifrost_types::IdentityId(pq("identity")),
                patch,
            )
            .await
        } else {
            let account = VacationAccount::new(client, "primary");
            vacation_set(
                Some(account),
                VacationConfig {
                    is_enabled: true,
                    subject: None,
                    body_text: None,
                    body_html: None,
                    starts_at: None,
                    ends_at: None,
                },
            )
            .await
        };
        let error = result.expect_err("omission cannot confirm saved settings");
        assert!(matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Protocol(
                bifrost_types::ProtocolErrorKind::PartialResponse
            )
        ));
    }
}

/// BITES the owner check on identity writes: an identity id naming another
/// account, or none, is refused before any request. Sent on, it would edit a
/// same-id identity of whichever account is the Submission primary now -
/// somebody else's signature.
#[tokio::test]
async fn an_identity_not_listed_by_this_submission_account_is_refused_before_io() {
    for raw in [
        "identity".to_owned(),
        super::super::foreign::encode_object("former", "identity"),
    ] {
        // The `unexpected` server panics on any request.
        let client = crate::test_wire::client(
            &crate::test_wire::server(crate::test_wire::unexpected),
            search_session(),
        );
        let mut patch = bifrost_types::IdentityPatch::default();
        patch.name = Some("Renamed".into());
        let error = identity_update(
            Some(SubmissionAccount::new(client, "primary")),
            bifrost_types::IdentityId(raw.clone()),
            patch,
        )
        .await
        .expect_err("not this account's identity");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Identity),
            "{raw}"
        );
    }
}

/// A send selecting an identity of another account (or one naming none) is
/// refused before the identity lookup: a same-id identity of the sending
/// account would be another persona than the one the user picked.
#[tokio::test]
async fn a_send_selecting_another_accounts_identity_is_refused_before_io() {
    for raw in [
        "identity-selected".to_owned(),
        super::super::foreign::encode_object("former", "identity-selected"),
    ] {
        let transport = SendTransport::new(false, false, false, false);
        let mut request = basic_send_request();
        request.identity = Some(bifrost_types::IdentityId(raw.clone()));
        let error = send_message(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            3600,
            None,
            request,
        )
        .await
        .expect_err("not this account's identity");
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::IdentitySelection),
            "{raw}"
        );
        assert!(transport.method_sequence().is_empty(), "{raw}");
    }
}

#[test]
fn container_wire_ids_strip_only_the_selected_owner() {
    let shared = ContainerId(super::super::foreign::encode_foreign("shared", "mbx").0);
    let registry = crate::sync::registry::test_registry(
        "primary",
        &[bifrost_types::CursorScope::Folder(
            super::super::foreign::encode_foreign_account("shared"),
        )],
    );
    assert_eq!(
        container_wire_id(&shared, registry.shared_slot("shared").unwrap()).as_str(),
        "mbx"
    );
    assert_eq!(
        container_wire_id(&shared, &registry.primary).as_str(),
        shared.0
    );
    assert_eq!(
        container_wire_id(&ContainerId(pq("mbx")), &registry.primary).as_str(),
        "mbx"
    );
}

#[tokio::test]
async fn container_changes_require_an_answer_for_the_requested_id() {
    for rename in [true, false] {
        let client = crate::client::Client::with_transport(
            OmittingSetTransport::default(),
            search_session(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        let mail = crate::sync::registry::Slot::new(client, "primary");
        let result = if rename {
            container_rename(mail, ContainerId("mbx".into()), "Renamed".to_string(), None).await
        } else {
            container_move(mail, ContainerId("mbx".into()), None).await
        };
        let error = result.expect_err("newState alone does not acknowledge this id");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::Protocol(
                bifrost_types::ProtocolErrorKind::PartialResponse
            )
        );
        assert_eq!(
            error.operation(),
            Some(if rename {
                AccountOperation::ContainerRename
            } else {
                AccountOperation::ContainerMove
            })
        );
    }
}

#[tokio::test]
async fn container_move_refuses_a_parent_in_another_account() {
    let client = crate::client::Client::with_transport(
        OmittingSetTransport::default(),
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let error = container_move(
        crate::sync::registry::Slot::new(client, "shared"),
        ContainerId(super::super::foreign::encode_foreign("shared", "mbx").0),
        Some(ContainerId(pq("parent"))),
    )
    .await
    .expect_err("different owners");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
}

#[tokio::test]
async fn shared_child_create_returns_a_qualified_container() {
    let client = crate::client::Client::with_transport(
        OmittingSetTransport {
            created: Some(serde_json::json!({"c0": {"id": "child"}})),
        },
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let child = container_create(
        crate::sync::registry::Slot::new(client, "shared"),
        ContainerKind::Folder,
        "new".to_string(),
        Some(ContainerId(
            super::super::foreign::encode_foreign("shared", "parent").0,
        )),
        None,
    )
    .await
    .expect("created");
    assert_eq!(
        child.id().expect("the server named the mailbox").0,
        super::super::foreign::encode_foreign("shared", "child").0
    );
}

/// The direct single-id mail writes classify an omitted set answer as a
/// reconcilable or retryable partial response, never the terminal
/// `MissingField` a missing id once translated to.
#[tokio::test]
async fn an_omitted_mail_set_answer_is_a_partial_response() {
    let partial = bifrost_types::AccountErrorKind::Protocol(
        bifrost_types::ProtocolErrorKind::PartialResponse,
    );
    let mail = || {
        let mut session = serde_json::to_value(search_session()).unwrap();
        session["primaryAccounts"]["urn:ietf:params:jmap:submission"] =
            serde_json::json!("primary");
        let client = crate::client::Client::with_transport(
            OmittingSetTransport::default(),
            serde_json::from_value(session).unwrap(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        crate::sync::registry::Slot::new(client, "primary")
    };
    let states = send_state_map;
    // `draft_update` reads the stored draft before it writes; its omitted
    // replacement answer is pinned with the draft-update tests.
    let discard = draft_discard(
        crate::sync::registry::Slot::from_test(mail(), states()),
        None,
        bifrost_types::DraftHandle(pq("d1")),
    )
    .await
    .unwrap_err();
    assert_eq!(discard.kind(), &partial, "{discard:?}");
    assert!(matches!(
        discard.recovery(),
        bifrost_types::RecoveryClass::Reconcile(_)
    ));

    let delete = container_delete(mail(), ContainerId("mbx".into()))
        .await
        .unwrap_err();
    assert_eq!(delete.kind(), &partial, "{delete:?}");

    let create = container_create(mail(), ContainerKind::Folder, "new".to_string(), None, None)
        .await
        .unwrap_err();
    assert_eq!(create.kind(), &partial, "{create:?}");
    assert!(create.recovery().requires_reconciliation(), "{create:?}");

    let cancel = cancel_scheduled_send(
        (mail())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("sub")),
    )
    .await
    .unwrap_err();
    assert_eq!(cancel.kind(), &partial, "{cancel:?}");
}

/// A mailbox create answered in the success map without a usable id is an
/// unidentified success, never handed back as `ContainerId("")`.
#[tokio::test]
async fn a_created_mailbox_without_a_usable_id_is_an_unidentified_success() {
    let run = |created: serde_json::Value| async move {
        let client = crate::client::Client::with_transport(
            OmittingSetTransport {
                created: Some(created),
            },
            search_session(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        container_create(
            crate::sync::registry::Slot::new(client, "primary"),
            ContainerKind::Folder,
            "new".to_string(),
            None,
            None,
        )
        .await
    };
    for entry in [serde_json::json!({}), serde_json::json!({"id": ""})] {
        let created = run(serde_json::json!({"c0": entry}))
            .await
            .expect("an acknowledged create is a success");
        crate::sync::error::assert_unidentified_create(&created);
    }
    let result = run(serde_json::json!({"c0": {"id": "mbx-1"}})).await;
    assert_eq!(
        result.expect("a usable created id").id(),
        Some(&ContainerId(pq("mbx-1")))
    );
}

#[tokio::test]
async fn jmap_preserves_the_directory_named_by_a_shared_owner() {
    use crate::sync::registry::{Registry, Slot};
    use serde_json::json;
    let mut doc = serde_json::to_value(search_session()).unwrap();
    let uri = "urn:ietf:params:jmap:principals";
    doc["capabilities"][uri] = json!({});
    doc["primaryAccounts"][uri] = json!("primary");
    doc["accounts"]["primary"]["accountCapabilities"][uri] = json!({});
    doc["accounts"]["shared"]["accountCapabilities"]["urn:ietf:params:jmap:principals:owner"] =
        json!({"principalId": "p-owner", "accountIdForPrincipal": "directory"});
    doc["accounts"]["directory"] = json!({
        "name": "Directory", "isPersonal": true, "isReadOnly": true,
        "accountCapabilities": {uri: {}}
    });
    doc["accounts"]["shared"]["name"] = json!("label@example.test");
    for returned in ["p-owner", "someone-else"] {
        let client = crate::client::Client::with_transport(
            RightsTransport(returned),
            serde_json::from_value(doc.clone()).unwrap(),
            "https://example.test/.well-known/jmap",
        )
        .unwrap();
        let mut registry = Registry::new(Slot::new(client.clone(), "primary"));
        registry.insert_shared(Slot::new(client, "shared"));
        let list = containers_list(Arc::new(registry)).await.unwrap();
        if returned == "p-owner" {
            assert!(
                list.containers
                    .iter()
                    .any(|c| c.owner_email.as_deref() == Some("owner@example.test"))
            );
        } else {
            assert!(list.containers.iter().all(|c| c.owner_email.is_none()));
        }
    }
}

/// A share whose `Mailbox/get` answers without `myRights` projected
/// as `rights: None` - byte-identical to a protocol that has no
/// rights notion at all - so the sidebar could not tell "this share
/// is read-only" from "rights were never reported". The container
/// still lists (a share with unknown rights beats a missing share),
/// but the omission is now a `SkippedScope` naming that container.
#[tokio::test]
async fn a_share_omitting_my_rights_is_reported_as_a_degradation() {
    let client = crate::client::Client::with_transport(
        RightsTransport("p-owner"),
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mut foreign = HashMap::new();
    foreign.insert(
        "shared".into(),
        crate::sync::registry::Slot::new(client.clone(), "shared"),
    );
    let foreign = crate::sync::registry::Registry::from_test(
        crate::sync::registry::Slot::new(client, "primary"),
        Arc::new(foreign),
    );

    let (containers, skipped) =
        fetch_foreign_containers(&foreign, &HashMap::new(), AccountOperation::ContainersList).await;

    // Both shares are still listed.
    assert_eq!(containers.len(), 2);
    let bare = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-bare").0);
    assert!(
        containers
            .iter()
            .find(|c| c.id == bare)
            .expect("the bare share is listed")
            .rights
            .is_none()
    );

    // Exactly the rights-less one is classified.
    assert_eq!(skipped.len(), 1);
    assert_eq!(
        skipped[0].scope,
        bifrost_types::ErrorScope::Mailbox {
            id: bare.0.clone().into()
        }
    );
    assert_eq!(
        *skipped[0].error.kind(),
        bifrost_types::AccountErrorKind::Protocol(bifrost_types::ProtocolErrorKind::MissingField)
    );
}

fn projection_email(value: serde_json::Value) -> Email {
    serde_json::from_value(value).expect("email deserializes")
}

fn project(
    requested: &[&str],
    not_found: &[&str],
    rows: Vec<serde_json::Value>,
) -> crate::Result<(Vec<ThreadId>, Vec<EmailId>)> {
    let requested: Vec<_> = requested.iter().copied().map(EmailId::new).collect();
    let not_found: Vec<_> = not_found.iter().copied().map(EmailId::new).collect();
    reconcile_search_threads(
        &requested,
        &not_found,
        rows.into_iter().map(projection_email).collect(),
        crate::core::answer::AnswerContext {
            method: "Email/get",
            guarded: false,
            write: false,
        },
    )
}

/// A thread search is a query for emails projected onto their threads.
/// An email `Email/get` declares `notFound` was deleted after the query
/// and is simply absent; one thread hit by two messages is one thread;
/// a row for an email nobody asked for (or with an empty id) answers
/// nothing. Nothing rides `failed_ids`, whose namespace is threads.
#[test]
fn search_thread_projection_drops_deleted_hits_and_dedups_threads() {
    let items = project(
        &["M0", "M1", "M2"],
        &["M0", "UNASKED-GONE"],
        vec![
            serde_json::json!({"id": "M1", "threadId": "T1"}),
            serde_json::json!({"id": "UNASKED", "threadId": "T-foreign"}),
            serde_json::json!({"id": "", "threadId": "T-empty"}),
            serde_json::json!({"id": "M2", "threadId": "T1"}),
        ],
    )
    .expect("a deleted hit is not a failure");
    assert_eq!(items, (vec![ThreadId("T1".to_string())], Vec::new()));
}

/// BITES the unplaced lane: a row without the mandatory `threadId` (absent
/// or empty) is a confirmed match with no thread, returned by its requested
/// id in query order beside the placed threads instead of failing the page.
#[test]
fn search_thread_projection_reports_a_thread_less_email_as_unplaced() {
    let (items, unplaced) = project(
        &["M3", "M1", "M5"],
        &[],
        vec![
            serde_json::json!({"id": "M1", "threadId": "T1"}),
            serde_json::json!({"id": "M3"}),
            serde_json::json!({"id": "M5", "threadId": ""}),
        ],
    )
    .expect("a thread-less row does not fail the page");
    assert_eq!(items, vec![ThreadId("T1".to_string())]);
    assert_eq!(unplaced, vec![EmailId::new("M3"), EmailId::new("M5")]);
}

/// An unplaced hit names its email in the owner-qualified object namespace
/// `search_messages` uses, and carries a contract violation scoped to it.
#[test]
fn an_unplaced_search_hit_is_owner_qualified() {
    let hits = unplaced_hits(
        Some("shared"),
        vec!["M3".to_string()],
        bifrost_types::AccountOperation::Search,
    );
    let qualified = super::super::foreign::encode_object("shared", "M3");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, ObjectId(qualified.clone()));
    assert_eq!(
        *hits[0].error.kind(),
        bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::ContractViolation
        )
    );
    assert_eq!(
        hits[0].error.scope(),
        Some(&bifrost_types::ErrorScope::Message {
            id: qualified.into()
        })
    );
}

/// BITES the projection's failure rule for an answer that contradicts
/// itself: an id in neither list, an id carried by two rows naming
/// different threads and an id carried by a row beside `notFound` each
/// fail the page; the first failure in query order names the error.
#[test]
fn search_thread_projection_fails_on_a_self_contradicting_answer() {
    let ok = serde_json::json!({"id": "M1", "threadId": "T1"});
    let err = project(&["M1", "M4"], &[], vec![ok.clone()]).expect_err("an unanswered id fails");
    assert!(matches!(err, crate::Error::IdUnanswered { ref id, .. } if id == "M4"));
    // An empty id names no email, so a row carrying one answers nothing,
    // not even a requested empty id.
    let err = project(
        &["M1", ""],
        &[],
        vec![
            ok.clone(),
            serde_json::json!({"id": "", "threadId": "T-empty"}),
        ],
    )
    .expect_err("an empty-id row answers nothing");
    assert!(matches!(err, crate::Error::IdUnanswered { ref id, .. } if id.is_empty()));
    let err = project(
        &["M1", "M2", "M4"],
        &[],
        vec![
            ok.clone(),
            serde_json::json!({"id": "M2", "threadId": "T2"}),
            serde_json::json!({"id": "M2", "threadId": "T-other"}),
        ],
    )
    .expect_err("two rows for one id fail");
    assert!(matches!(err, crate::Error::IdContradicted { ref id, .. } if id == "M2"));
    let err = project(
        &["M1", "M3"],
        &["M3"],
        vec![ok, serde_json::json!({"id": "M3", "threadId": "T3"})],
    )
    .expect_err("a row beside notFound is no deletion");
    assert!(matches!(err, crate::Error::IdContradicted { ref id, .. } if id == "M3"));
}

/// A JMAP boundary that expands one thread to a growing message set:
/// the first `Thread/get` answers one message, every later one answers
/// two. A `move_thread` that resolved the thread per leg would add
/// only M1 to the target and then remove BOTH M1 and M2 from the
/// source, stranding M2 with no membership at all.
struct GrowingThreadTransport {
    thread_gets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    sets: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for GrowingThreadTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        let name = call[0].as_str().expect("method name").to_string();
        let call_id = call[2].as_str().expect("call id").to_string();
        let arguments = match name.as_str() {
            "Thread/get" => {
                let seen = self
                    .thread_gets
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let email_ids = if seen == 0 {
                    serde_json::json!(["M1"])
                } else {
                    serde_json::json!(["M1", "M2"])
                };
                serde_json::json!({
                    "accountId": "primary",
                    "state": "t1",
                    "list": [{"id": "T1", "emailIds": email_ids}],
                    "notFound": []
                })
            }
            "Email/get" => serde_json::json!({
                "accountId": "primary",
                "state": if self.sets.lock().unwrap().is_empty() { "s1" } else { "s2" },
                "list": [{"id": "M1", "keywords": {}}],
                "notFound": []
            }),
            "Email/set" => {
                self.sets.lock().expect("sets").push(call[1].clone());
                let updated: serde_json::Map<String, serde_json::Value> = call[1]["update"]
                    .as_object()
                    .expect("update map")
                    .keys()
                    .map(|id| (id.clone(), serde_json::Value::Null))
                    .collect();
                serde_json::json!({
                    "accountId": "primary",
                    "oldState": "s1",
                    "newState": "s2",
                    "updated": updated
                })
            }
            other => panic!("unexpected method {other}"),
        };
        let response = serde_json::json!({
            "sessionState": "session-1",
            "methodResponses": [[name, arguments, call_id]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

/// The two legs of a thread move must run over ONE resolved id set.
/// Re-resolving between them let a message that arrived in the middle
/// be removed from the source without ever being added to the target.
#[tokio::test]
async fn a_thread_move_resolves_the_thread_once_for_both_legs() {
    let thread_gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mail, states) = growing_thread_mail(&thread_gets, &sets);

    move_thread(
        crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        ThreadId(pq("T1")),
        ContainerId(pq("archive")),
        Some(ContainerId(pq("inbox"))),
    )
    .await
    .expect("move succeeds");

    assert_eq!(
        thread_gets.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the thread must be resolved once for both legs"
    );
    let sets = sets.lock().expect("sets");
    assert_eq!(sets.len(), 2, "two legs, one Email/set each");
    let ids_of = |call: &serde_json::Value| {
        let mut ids: Vec<String> = call["update"]
            .as_object()
            .expect("update map")
            .keys()
            .cloned()
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        ids_of(&sets[0]),
        ids_of(&sets[1]),
        "both legs must address the same message set"
    );
}

/// The double always answers thread `T1`. A move of `T9` must not take
/// `T1`'s members as its own: that would move another conversation.
#[tokio::test]
async fn a_thread_target_answered_by_an_unrelated_thread_writes_nothing() {
    let thread_gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mail, states) = growing_thread_mail(&thread_gets, &sets);

    let error = move_thread(
        crate::sync::registry::Slot::from_test(mail, states),
        ThreadId(pq("T9")),
        ContainerId(pq("archive")),
        Some(ContainerId(pq("inbox"))),
    )
    .await
    .expect_err("an unrelated thread row is no answer");

    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::PartialResponse
        )
    );
    assert_eq!(error.operation(), Some(AccountOperation::BulkMove));
    assert!(sets.lock().expect("sets").is_empty(), "nothing is written");
}

fn growing_thread_mail(
    thread_gets: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    sets: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) -> (crate::sync::registry::Slot, StateMap) {
    let session: crate::core::session::Session = serde_json::from_value(serde_json::json!({
        "capabilities": {
            "urn:ietf:params:jmap:core": {
                "maxSizeUpload": 1000,
                "maxConcurrentUpload": 2,
                "maxSizeRequest": 100_000,
                "maxConcurrentRequests": 4,
                "maxCallsInRequest": 8,
                "maxObjectsInGet": 256,
                "maxObjectsInSet": 256,
                "collationAlgorithms": []
            },
            "urn:ietf:params:jmap:mail": {}
        },
        "accounts": {
            "primary": {"name": "Primary", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": {"urn:ietf:params:jmap:mail": {}}}
        },
        "primaryAccounts": {"urn:ietf:params:jmap:mail": "primary"},
        "username": "user@example.test",
        "apiUrl": "https://example.test/jmap/api",
        "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
        "uploadUrl": "https://example.test/upload/{accountId}",
        "eventSourceUrl": "https://example.test/eventsource",
        "state": "session-1"
    }))
    .expect("session parses");
    let client = crate::client::Client::with_transport(
        GrowingThreadTransport {
            thread_gets: std::sync::Arc::clone(thread_gets),
            sets: std::sync::Arc::clone(sets),
        },
        session,
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());
    (mail, states)
}

/// The search page cursor is a bare integer position, so the query it
/// pages MUST carry an explicit comparator: RFC 8621 gives an unsorted
/// `Email/query` a server-defined order with no stability guarantee, and
/// paging an unstable order duplicates and skips results.
#[test]
fn a_search_query_pins_its_sort_order() {
    let mut request = SearchRequest::default();
    request.limit = Some(10);
    let query = build_search_query(
        request,
        true,
        20,
        10,
        SearchDialect::default(),
        AccountOperation::Search,
    )
    .expect("filter is supported");
    let value = serde_json::to_value(&query).expect("query serializes");

    assert_eq!(
        value.get("sort"),
        Some(&serde_json::json!([
            {"isAscending": false, "property": "receivedAt"}
        ]))
    );
    assert_eq!(value.get("position"), Some(&serde_json::json!(20)));
    assert_eq!(value.get("limit"), Some(&serde_json::json!(10)));
    assert_eq!(value.get("collapseThreads"), Some(&serde_json::json!(true)));
}

/// On a Cyrus session `Attachment(Name)` is the bare `attachmentName` leaf
/// under any operator, and the query names the extension in `using` exactly
/// when such a leaf is present. Attachment-type search stays refused.
#[test]
fn attachment_name_search_uses_the_cyrus_extension_when_advertised() {
    use crate::core::method::JmapMethod;
    use bifrost_types::{AccountErrorKind, AttachmentFilter, MediaTypePattern, RequestErrorKind};
    let cyrus = SearchDialect {
        attachment_name: true,
        ..SearchDialect::default()
    };
    let query_of = |filter: SearchFilter| {
        build_search_query(
            SearchRequest::filter(filter),
            false,
            0,
            10,
            cyrus,
            AccountOperation::Search,
        )
    };

    let query = query_of(SearchFilter::Or(vec![
        SearchFilter::Not(Box::new(SearchFilter::Attachment(AttachmentFilter::Name(
            "invoice".into(),
        )))),
        SearchFilter::Subject("urgent".into()),
    ]))
    .expect("the extension answers a name search");
    assert_eq!(
        serde_json::to_value(&query).expect("serializes")["filter"],
        serde_json::json!({"operator": "OR", "conditions": [
            {"operator": "NOT", "conditions": [{"attachmentName": "invoice"}]},
            {"subject": "urgent"},
        ]})
    );
    assert_eq!(
        query.additional_capabilities(),
        vec![crate::email::query::CYRUS_MAIL_CAPABILITY]
    );

    let plain = query_of(SearchFilter::Attachment(AttachmentFilter::Any)).expect("presence");
    assert!(plain.additional_capabilities().is_empty());

    let err = query_of(SearchFilter::Attachment(AttachmentFilter::MediaType(
        MediaTypePattern::parse("application/pdf").unwrap(),
    )))
    .expect_err("no attachment-type condition");
    assert!(matches!(err.kind(), AccountErrorKind::Unsupported(_)));

    let err = query_of(SearchFilter::Attachment(AttachmentFilter::Name(" ".into())))
        .expect_err("blank name");
    assert!(matches!(
        err.kind(),
        AccountErrorKind::Request(RequestErrorKind::Malformed)
    ));
}

#[test]
fn sent_date_search_requires_the_stalwart_capability_and_preserves_bounds() {
    use crate::core::method::JmapMethod;
    use std::time::{Duration, UNIX_EPOCH};

    let filter = SearchFilter::DateRange {
        after: Some(UNIX_EPOCH + Duration::from_secs(10)),
        before: Some(UNIX_EPOCH + Duration::from_millis(20_500)),
    };
    let build = |dialect| {
        build_search_query(
            SearchRequest::filter(filter.clone()),
            false,
            0,
            10,
            dialect,
            AccountOperation::SearchMessages,
        )
    };
    let error = build(SearchDialect::default()).expect_err("extension must be advertised");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::SearchMessages)
    );

    let mut session = serde_json::to_value(search_session()).unwrap();
    let capability = crate::email::query::STALWART_CAPABILITY;
    session["capabilities"][capability] = serde_json::json!({});
    let session = serde_json::from_value(session).unwrap();
    let query = build(SearchDialect::of(&session)).unwrap();
    assert_eq!(query.additional_capabilities(), [capability]);
    assert_eq!(
        serde_json::to_value(query).unwrap()["filter"],
        serde_json::json!({
            "operator": "AND",
            "conditions": [
                {"sentAfter":"1970-01-01T00:00:09Z"},
                {"sentBefore":"1970-01-01T00:00:21Z"}
            ]
        })
    );
}

/// The dialect is read from the session's advertised capabilities.
#[test]
fn search_dialect_follows_the_cyrus_capability() {
    let session = |extra: serde_json::Value| -> crate::core::session::Session {
        let mut capabilities = serde_json::json!({"urn:ietf:params:jmap:core": {
            "maxSizeUpload": 50_000_000,
            "maxConcurrentUpload": 4,
            "maxSizeRequest": 10_000_000,
            "maxConcurrentRequests": 4,
            "maxCallsInRequest": 16,
            "maxObjectsInGet": 500,
            "maxObjectsInSet": 500,
            "collationAlgorithms": []
        }});
        if let serde_json::Value::Object(extra) = extra {
            capabilities.as_object_mut().unwrap().extend(extra);
        }
        serde_json::from_value(serde_json::json!({
            "capabilities": capabilities,
            "accounts": {},
            "primaryAccounts": {},
            "username": "u",
            "apiUrl": "https://example.test/api",
            "downloadUrl": "https://example.test/d/{accountId}/{blobId}/{name}?type={type}",
            "uploadUrl": "https://example.test/u/{accountId}",
            "eventSourceUrl": "https://example.test/e?types={types}&closeafter={closeafter}&ping={ping}",
            "state": "s",
        }))
        .expect("session parses")
    };
    assert!(
        SearchDialect::of(&session(serde_json::json!({
            "https://cyrusimap.org/ns/jmap/mail": {}
        })))
        .attachment_name
    );
    assert!(!SearchDialect::of(&session(serde_json::json!({}))).attachment_name);
}

/// Without a server extension JMAP has no attachment-name or attachment-type
/// condition, so the wire projection refuses those forms rather than sending
/// a `text` search over other fields (the search doors answer `Name` by
/// client verification instead; see `search_verify_tests.rs`). The old
/// full-text behaviour composes as
/// `Attachment(Any)` plus a raw leaf.
#[test]
fn attachment_search_maps_only_presence_and_the_raw_leaf_is_text() {
    use bifrost_types::{AccountErrorKind, AttachmentFilter, MediaTypePattern, RequestErrorKind};
    let filter_of = |filter: SearchFilter| {
        build_search_query(
            SearchRequest::filter(filter),
            false,
            0,
            10,
            SearchDialect::default(),
            AccountOperation::Search,
        )
        .map(|query| serde_json::to_value(&query).expect("serializes")["filter"].clone())
    };

    let composed = filter_of(SearchFilter::Or(vec![
        SearchFilter::And(vec![
            SearchFilter::Attachment(AttachmentFilter::Any),
            SearchFilter::ProviderQuery(" invoice ".into()),
        ]),
        SearchFilter::Subject("urgent".into()),
    ]))
    .expect("presence and raw text are supported");
    assert_eq!(
        composed,
        serde_json::json!({"operator": "OR", "conditions": [
            {"operator": "AND", "conditions": [
                {"hasAttachment": true},
                {"text": " invoice "},
            ]},
            {"subject": "urgent"},
        ]})
    );

    for refused in [
        AttachmentFilter::Name("invoice".into()),
        AttachmentFilter::MediaType(MediaTypePattern::parse("application/pdf").unwrap()),
    ] {
        let err = filter_of(SearchFilter::Not(Box::new(SearchFilter::Attachment(
            refused,
        ))))
        .expect_err("no JMAP condition");
        assert!(matches!(err.kind(), AccountErrorKind::Unsupported(_)));
    }

    for blank in [
        SearchFilter::ProviderQuery("  ".into()),
        SearchFilter::Attachment(AttachmentFilter::Name(" ".into())),
    ] {
        let err = filter_of(blank).expect_err("blank operand");
        assert!(matches!(
            err.kind(),
            AccountErrorKind::Request(RequestErrorKind::Malformed)
        ));
    }
}

/// Scripted `Email/query` + `Email/get` server for the search routing
/// tests. Records every request so the account the query addressed and
/// the ids it carried can be asserted.
#[derive(Clone)]
struct SearchTransport {
    requests: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}

impl SearchTransport {
    fn new() -> Self {
        Self {
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn calls(&self, method: &str) -> Vec<serde_json::Value> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .filter(|call| call[0] == serde_json::json!(method))
            .map(|call| call[1].clone())
            .collect()
    }
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for SearchTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        self.requests.lock().expect("requests").push(call.clone());
        let name = call[0].as_str().expect("method name").to_string();
        let call_id = call[2].as_str().expect("call id").to_string();
        let account_id = call[1]["accountId"].clone();
        let arguments = match name.as_str() {
            "Email/query" => serde_json::json!({
                "accountId": account_id,
                "queryState": "q-1",
                "canCalculateChanges": false,
                "position": call[1]["position"].clone(),
                // Three hits, one served per page: a page is short of
                // `total`, so the walk continues on `total`, not on the
                // page having come back full.
                "total": 3,
                "ids": ["M1"]
            }),
            "Email/get" => serde_json::json!({
                "accountId": account_id,
                "state": "s-1",
                "list": [{"id": "M1", "threadId": "T1"}],
                "notFound": []
            }),
            other => panic!("unexpected method {other}"),
        };
        Ok(bytes::Bytes::from(
            serde_json::json!({
                "sessionState": "session-1",
                "methodResponses": [[name, arguments, call_id]]
            })
            .to_string(),
        ))
    }
}

fn search_session() -> crate::core::session::Session {
    serde_json::from_value(serde_json::json!({
        "capabilities": {
            "urn:ietf:params:jmap:core": {
                "maxSizeUpload": 1000,
                "maxConcurrentUpload": 2,
                "maxSizeRequest": 100_000,
                "maxConcurrentRequests": 4,
                "maxCallsInRequest": 8,
                "maxObjectsInGet": 256,
                "maxObjectsInSet": 256,
                "collationAlgorithms": []
            },
            "urn:ietf:params:jmap:mail": {}
        },
        "accounts": {
            "primary": {"name": "Primary", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": {"urn:ietf:params:jmap:mail": {}}},
            "shared": {"name": "Shared", "isPersonal": false, "isReadOnly": false,
                "accountCapabilities": {"urn:ietf:params:jmap:mail": {}}}
        },
        "primaryAccounts": {"urn:ietf:params:jmap:mail": "primary"},
        "username": "user@example.test",
        "apiUrl": "https://example.test/jmap/api",
        "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
        "uploadUrl": "https://example.test/upload/{accountId}",
        "eventSourceUrl": "https://example.test/eventsource",
        "state": "session-1"
    }))
    .expect("session parses")
}

/// Primary handle, foreign routing table, and the scripted transport
/// backing both.
type SearchHandles = (
    MailAccount,
    Arc<HashMap<crate::core::id::AccountId, MailAccount>>,
    SearchTransport,
);

/// Primary handle plus one registered share (`shared`), over one
/// scripted transport.
fn search_handles() -> SearchHandles {
    let transport = SearchTransport::new();
    let client = crate::client::Client::with_transport(
        transport.clone(),
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let primary = crate::sync::registry::Slot::new(client.clone(), "primary");
    let mut foreign = HashMap::new();
    foreign.insert(
        "shared".into(),
        crate::sync::registry::Slot::new(client, "shared"),
    );
    (primary, Arc::new(foreign), transport)
}

fn in_container(id: ContainerId) -> SearchRequest {
    let mut request = SearchRequest::default();
    request.filter = Some(SearchFilter::In(id));
    request.limit = Some(1);
    request
}

/// The defect: a `SearchFilter::In` naming a shared mailbox sent the
/// owner-QUALIFIED id as `inMailbox` to the PRIMARY account, which
/// matches nothing, so the consumer got an empty page and no error.
/// The query must address the owner with the native mailbox id, and
/// the hits must come back in the foreign object namespace.
#[tokio::test]
async fn a_foreign_container_search_routes_to_its_owner_account() {
    let (primary, foreign, transport) = search_handles();
    let container = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-1").0);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        in_container(container),
    )
    .await
    .expect("search succeeds");

    let queries = transport.calls("Email/query");
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0]["accountId"], serde_json::json!("shared"));
    assert_eq!(
        queries[0]["filter"]["inMailbox"],
        serde_json::json!("mbx-1"),
        "the owner qualifier must be stripped from the wire filter"
    );
    assert_eq!(
        page.items,
        vec![ObjectId(super::super::foreign::encode_object(
            "shared", "M1"
        ))]
    );
}

/// The thread door projects query hits through `Email/get`. Both legs
/// must run against the owner, and the thread ids must be qualified:
/// a bare foreign thread id asserts primary ownership, and every
/// thread-keyed door would then act on an unrelated primary thread.
#[tokio::test]
async fn a_foreign_thread_search_qualifies_its_thread_ids() {
    let (primary, foreign, transport) = search_handles();
    let container = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-1").0);

    let page = search(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        in_container(container),
    )
    .await
    .expect("search succeeds");

    let gets = transport.calls("Email/get");
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0]["accountId"], serde_json::json!("shared"));
    assert_eq!(
        gets[0]["ids"],
        serde_json::json!(["M1"]),
        "the follow-up get sends native ids to the owner"
    );
    assert_eq!(
        page.page.items,
        vec![ThreadId(super::super::foreign::encode_object(
            "shared", "T1"
        ))]
    );
    assert!(page.unplaced.is_empty());
}

#[tokio::test]
async fn search_messages_retains_its_operation_on_local_filter_refusal() {
    let (primary, foreign, transport) = search_handles();
    let error = search_messages(
        Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        SearchRequest::filter(SearchFilter::Not(Box::new(SearchFilter::ProviderQuery(
            " ".into(),
        )))),
    )
    .await
    .expect_err("blank operands are malformed");
    assert_eq!(error.operation(), Some(AccountOperation::SearchMessages));
    assert!(transport.calls("Email/query").is_empty());
}

/// An `In` naming a share this session cannot reach must fail
/// honestly, before the wire. Falling back to the primary account is
/// the silent-empty-result defect in a different costume.
#[tokio::test]
async fn an_unregistered_foreign_container_search_is_refused() {
    let (primary, foreign, transport) = search_handles();
    let container = ContainerId(super::super::foreign::encode_foreign("ghost", "mbx-1").0);

    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        in_container(container),
    )
    .await
    .expect_err("an unreachable share is an error");

    // The folder has no usable route: a local not-found naming it, as at
    // every door, never an empty page from another account.
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Mailbox)
    );
    assert_eq!(
        error.scope(),
        Some(&ErrorScope::Mailbox {
            id: super::super::foreign::encode_foreign("ghost", "mbx-1")
                .0
                .into()
        })
    );
    assert!(
        transport.calls("Email/query").is_empty(),
        "nothing may reach the wire"
    );
}

/// A blank operand is refused on the tree as written, wherever it sits and
/// before routing can report a sibling first: an `Or` beside a valid leaf,
/// or a qualified folder whose mailbox part is blank under an owner this
/// session cannot reach.
#[tokio::test]
async fn a_blank_search_operand_is_refused_before_routing() {
    let blank_native = ContainerId(super::super::foreign::encode_foreign("ghost", "").0);
    let cases = [
        (
            SearchFilter::Or(vec![
                SearchFilter::From("ann@example.test".into()),
                SearchFilter::Subject(" ".into()),
            ]),
            "subject search needs a value",
        ),
        (
            SearchFilter::And(vec![
                SearchFilter::In(ContainerId(
                    super::super::foreign::encode_foreign("ghost", "mbx-1").0,
                )),
                SearchFilter::Not(Box::new(SearchFilter::To(String::new()))),
            ]),
            "recipient search needs a value",
        ),
        (
            SearchFilter::In(blank_native),
            "folder search needs a folder",
        ),
        (
            SearchFilter::In(ContainerId(" ".into())),
            "folder search needs a folder",
        ),
        (
            SearchFilter::Labeled(bifrost_types::LabelId("\t".into())),
            "label search needs a label",
        ),
        (
            SearchFilter::Body(String::new()),
            "body search needs a value",
        ),
        (
            SearchFilter::ProviderQuery(" ".into()),
            "provider query leaf is empty",
        ),
    ];
    for (filter, detail) in cases {
        for messages in [true, false] {
            let (primary, foreign, transport) = search_handles();
            let registry =
                std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign));
            let request = SearchRequest::filter(filter.clone());
            let error = if messages {
                search_messages(registry, request).await.map(drop)
            } else {
                search(registry, request).await.map(drop)
            }
            .expect_err("a blank operand is malformed");
            assert!(
                matches!(
                    error.kind(),
                    bifrost_types::AccountErrorKind::Request(
                        bifrost_types::RequestErrorKind::Malformed
                    )
                ),
                "{error:?}"
            );
            assert!(format!("{error:?}").contains(detail), "{detail}: {error:?}");
            assert!(transport.calls("Email/query").is_empty());
        }
    }
}

#[test]
fn a_blank_request_level_query_is_no_query() {
    let mut request = SearchRequest::default();
    request.provider_query = Some("  ".into());
    let query = build_search_query(
        request,
        false,
        0,
        10,
        SearchDialect::default(),
        AccountOperation::SearchMessages,
    )
    .expect("blank request-level query");
    assert!(serde_json::to_value(query).unwrap().get("filter").is_none());
    // A nonblank one goes verbatim, untrimmed.
    let mut request = SearchRequest::default();
    request.provider_query = Some(" q3 ".into());
    let query = build_search_query(
        request,
        false,
        0,
        10,
        SearchDialect::default(),
        AccountOperation::SearchMessages,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(query).unwrap()["filter"]["text"],
        " q3 "
    );
}

/// One `Email/query` carries one `accountId`. Two `In` filters naming
/// different owners is an error, not an implicit union and not a
/// silent pick of one of them.
#[tokio::test]
async fn a_mixed_owner_search_filter_is_refused() {
    let (primary, foreign, transport) = search_handles();
    let mut request = SearchRequest::default();
    request.filter = Some(SearchFilter::And(vec![
        SearchFilter::In(ContainerId(
            super::super::foreign::encode_foreign("shared", "mbx-1").0,
        )),
        SearchFilter::In(ContainerId(pq("mbx-1"))),
    ]));

    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        request,
    )
    .await
    .expect_err("a cross-account filter is an error");

    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert!(transport.calls("Email/query").is_empty());
}

/// A search page cursor is a bare position into ONE account's result
/// order. It must name that account so a page 2 cannot be paged
/// against another one - which would duplicate and skip silently.
#[tokio::test]
async fn a_foreign_search_cursor_resumes_on_the_same_account() {
    let (primary, foreign, transport) = search_handles();
    let container = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-1").0);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        in_container(container),
    )
    .await
    .expect("search succeeds");
    let cursor = page.next_cursor.expect("a full page has a next cursor");
    assert_eq!(
        search_cursor_parts(cursor.as_bytes(), Some("shared")),
        (1, "q-1".to_string()),
        "the cursor names the account it was minted against, \
             the position it resumes at, and the queryState it belongs to"
    );

    // The same cursor replayed with another search in the same account
    // (another mailbox, same owner, same queryState) restarts paging
    // instead of paging that search by this one's offsets.
    let other = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-2").0);
    let mut replayed = in_container(other);
    replayed.page_cursor = Some(cursor.clone());
    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        replayed,
    )
    .await
    .expect_err("a cursor may not cross searches");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert_eq!(transport.calls("Email/query").len(), 1);

    // Page 2 with the same filter resumes on the same account at the
    // decoded position.
    let container = ContainerId(super::super::foreign::encode_foreign("shared", "mbx-1").0);
    let mut resume = in_container(container);
    resume.page_cursor = Some(cursor.clone());
    search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        resume,
    )
    .await
    .expect("resume succeeds");
    let queries = transport.calls("Email/query");
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[1]["accountId"], serde_json::json!("shared"));
    assert_eq!(queries[1]["position"], serde_json::json!(1));

    // The same cursor replayed with a primary-routing request is
    // refused rather than paging the primary account by the share's
    // offsets.
    let mut crossed = SearchRequest::default();
    crossed.limit = Some(1);
    crossed.page_cursor = Some(cursor);
    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        crossed,
    )
    .await
    .expect_err("a cursor may not cross accounts");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert_eq!(
        transport.calls("Email/query").len(),
        2,
        "the refused resume never reached the wire"
    );
}

/// The primary path names its account like any other: an `In` naming a
/// primary container addresses the primary account with the native
/// mailbox id, and the result ids and the cursor carry the primary's
/// accountId.
#[tokio::test]
async fn a_primary_container_search_names_the_primary_account() {
    let (primary, foreign, transport) = search_handles();

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        in_container(ContainerId(pq("mbx-1"))),
    )
    .await
    .expect("search succeeds");

    let queries = transport.calls("Email/query");
    assert_eq!(queries[0]["accountId"], serde_json::json!("primary"));
    assert_eq!(
        queries[0]["filter"]["inMailbox"],
        serde_json::json!("mbx-1")
    );
    assert_eq!(page.items, vec![ObjectId(pq("M1"))]);
    assert_eq!(
        search_cursor_parts(
            page.next_cursor.expect("a next cursor").as_bytes(),
            Some("primary")
        ),
        (1, "q-1".to_string())
    );
}

/// The position and `queryState` a search cursor carries for `owner`.
fn search_cursor_parts(cursor: &[u8], owner: Option<&str>) -> (u64, String) {
    let decoded =
        crate::sync::page_cursor::decode_search(Some(cursor), owner, AccountOperation::Search)
            .expect("a well-formed search cursor")
            .expect("a cursor was supplied");
    (decoded.position, decoded.query_state)
}

/// BITES the legacy refusal at the search door: an `In` naming no account
/// is refused by name before the wire, never searched in the primary.
#[tokio::test]
async fn an_unqualified_container_search_is_refused_before_the_wire() {
    let (primary, foreign, transport) = search_handles();
    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        in_container(ContainerId("mbx-1".to_string())),
    )
    .await
    .expect_err("an unqualified folder names no account");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Mailbox)
    );
    assert!(transport.calls("Email/query").is_empty());
}

/// A scripted `Email/query` server whose answers are given per call:
/// `(ids, total, queryState)`. Deliberately independent of
/// `SearchTransport`, whose single canned answer cannot express a
/// short page, an absent `total`, or a moving result set.
#[derive(Clone)]
struct PagingTransport {
    pages: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>>,
    positions: std::sync::Arc<std::sync::Mutex<Vec<i64>>>,
    /// When set, every response echoes this `position` instead of the
    /// one the request asked for - the "server ignores `position`" shape.
    forced_position: Option<i64>,
}

impl PagingTransport {
    fn new(pages: Vec<(Vec<&'static str>, Option<usize>, &'static str)>) -> Self {
        let pages = pages
            .into_iter()
            .map(|(ids, total, query_state)| {
                serde_json::json!({
                    "ids": ids,
                    "total": total,
                    "queryState": query_state,
                })
            })
            .collect();
        Self {
            pages: std::sync::Arc::new(std::sync::Mutex::new(pages)),
            positions: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            forced_position: None,
        }
    }

    fn echoing(mut self, position: i64) -> Self {
        self.forced_position = Some(position);
        self
    }

    fn positions(&self) -> Vec<i64> {
        self.positions.lock().expect("positions").clone()
    }
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for PagingTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        let name = call[0].as_str().expect("method name").to_string();
        assert_eq!(name, "Email/query", "these tests only page the query");
        let call_id = call[2].as_str().expect("call id").to_string();
        let position = call[1]["position"].as_i64().unwrap_or(0);
        self.positions.lock().expect("positions").push(position);
        let page = self
            .pages
            .lock()
            .expect("pages")
            .pop_front()
            .expect("an unscripted page was requested");
        let mut arguments = serde_json::json!({
            "accountId": call[1]["accountId"].clone(),
            "queryState": page["queryState"].clone(),
            "canCalculateChanges": false,
            "position": self.forced_position.unwrap_or(position),
            "ids": page["ids"].clone(),
        });
        if !page["total"].is_null() {
            arguments["total"] = page["total"].clone();
        }
        Ok(bytes::Bytes::from(
            serde_json::json!({
                "sessionState": "session-1",
                "methodResponses": [[name, arguments, call_id]]
            })
            .to_string(),
        ))
    }
}

type PagingHandles = (
    MailAccount,
    Arc<HashMap<crate::core::id::AccountId, MailAccount>>,
    PagingTransport,
);

fn paging_handles(pages: Vec<(Vec<&'static str>, Option<usize>, &'static str)>) -> PagingHandles {
    handles_for(PagingTransport::new(pages))
}

fn handles_for(transport: PagingTransport) -> PagingHandles {
    let client = crate::client::Client::with_transport(
        transport.clone(),
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let primary = crate::sync::registry::Slot::new(client, "primary");
    (primary, Arc::new(HashMap::new()), transport)
}

fn search_with_limit(limit: u32) -> SearchRequest {
    let mut request = SearchRequest::default();
    request.limit = Some(limit);
    request
}

/// The defect: `next_cursor` was derived from "the page came back full",
/// so a page short of its `limit` ended the walk in Done-shaped silence -
/// the consumer sees a complete search missing most of its hits. `total`
/// is the authority on whether more remains.
///
/// Note the fixture is a NON-CONFORMING server, deliberately. RFC 8620
/// s5.5 does not permit an arbitrary short non-final page (`ids` runs to
/// the end of the results or to the effective limit), which is what a
/// wrong justification in three comments and the reference used to
/// claim. The rule survives the correction: fullness is still not a
/// completion test, because it would rest on a `limit` echo a server may
/// omit, and `total` costs nothing to prefer.
#[tokio::test]
async fn a_short_non_final_page_still_yields_a_next_cursor() {
    let (primary, foreign, _transport) = paging_handles(vec![(vec!["M1", "M2"], Some(9), "q-1")]);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        search_with_limit(5),
    )
    .await
    .expect("search succeeds");

    assert_eq!(page.items.len(), 2, "the server served a short page");
    assert_eq!(page.estimated_total, Some(9));
    assert_eq!(
        page.next_cursor
            .map(|c| search_cursor_parts(c.as_bytes(), Some("primary"))),
        Some((2, "q-1".to_string())),
        "seven hits remain, so the walk must continue"
    );
}

/// The mirror case: a page that came back FULL but exhausted `total`
/// is final, and must not hand back a cursor that would page past the
/// end of the result set.
#[tokio::test]
async fn a_full_final_page_ends_the_walk() {
    let (primary, foreign, _transport) = paging_handles(vec![(vec!["M1", "M2"], Some(2), "q-1")]);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        search_with_limit(2),
    )
    .await
    .expect("search succeeds");

    assert!(page.next_cursor.is_none(), "position + served == total");
}

/// With no `total` the walk continues until an EMPTY page. Page fullness
/// used to be the fallback here and it truncated: the FIRST short page
/// ended the search in Done-shaped silence - the same defect
/// `a_short_non_final_page_still_yields_a_next_cursor` pins for the
/// total-bearing case, surviving on the other branch. The honest argument
/// for continue-until-empty is that an absent `total` is not evidence of
/// completion while a conforming empty page is conclusive; it is NOT
/// "the RFC permits an arbitrary short non-final page", which is false.
///
/// The rule transfers from the anchored PIM walks to this positional
/// cursor because the successor position is the server's own echo plus
/// what it served, and `validate_search_page` refuses an echo that
/// disagrees with the request, so it advances by at least one per
/// nonempty page.
///
/// Bite check: with the fullness fallback restored, the second assertion
/// fails - page two is short, so the walk would stop with M4 unread.
#[tokio::test]
async fn a_server_that_omits_total_pages_until_an_empty_page() {
    let (primary, foreign, transport) = paging_handles(vec![
        (vec!["M1", "M2"], None, "q-1"),
        (vec!["M3"], None, "q-1"),
        (vec!["M4"], None, "q-1"),
        (vec![], None, "q-1"),
    ]);

    let mut seen: Vec<String> = Vec::new();
    let mut cursor = None;
    for _ in 0..4 {
        let mut request = search_with_limit(2);
        request.page_cursor = cursor;
        let page = search_messages(
            std::sync::Arc::new(crate::sync::registry::Registry::from_test(
                primary.clone(),
                Arc::clone(&foreign),
            )),
            request,
        )
        .await
        .expect("search succeeds");
        seen.extend(page.items.iter().map(|id| id.0.clone()));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    assert_eq!(seen, vec![pq("M1"), pq("M2"), pq("M3"), pq("M4")]);
    assert!(cursor.is_none(), "the empty page is what ends it");
    assert_eq!(transport.positions(), vec![0, 2, 3, 4]);
}

/// The defect: page 2 was taken from whatever order the server had at
/// the time, with no check that it was the order page 1's position
/// indexed. One delivered message reorders `receivedAt desc` and the
/// window slides, silently duplicating one hit and dropping another.
/// A moved `queryState` must be refused, as a concurrency conflict the
/// caller resolves by searching again - never as terminal.
#[tokio::test]
async fn a_moved_query_state_refuses_the_next_page() {
    let (primary, foreign, _transport) = paging_handles(vec![
        (vec!["M1", "M2"], Some(9), "q-1"),
        (vec!["M2", "M3"], Some(10), "q-2"),
    ]);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        search_with_limit(2),
    )
    .await
    .expect("search succeeds");
    let mut resume = search_with_limit(2);
    resume.page_cursor = Some(page.next_cursor.expect("more remains"));

    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        resume,
    )
    .await
    .expect_err("a reordered result set must not be paged");

    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::ConcurrencyConflict
    );
    assert!(
        !error.recovery().is_terminal(),
        "ordinary mail delivery must not permanently kill search"
    );
}

/// An unmoved `queryState` is the normal case and must page through
/// without complaint, at the position the previous page ended on.
#[tokio::test]
async fn an_unmoved_query_state_pages_on() {
    let (primary, foreign, transport) = paging_handles(vec![
        (vec!["M1", "M2"], Some(4), "q-1"),
        (vec!["M3", "M4"], Some(4), "q-1"),
    ]);

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        search_with_limit(2),
    )
    .await
    .expect("search succeeds");
    let mut resume = search_with_limit(2);
    resume.page_cursor = Some(page.next_cursor.expect("more remains"));
    let second = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        resume,
    )
    .await
    .expect("resume succeeds");

    assert_eq!(transport.positions(), vec![0, 2]);
    assert_eq!(second.items, vec![ObjectId(pq("M3")), ObjectId(pq("M4"))]);
    assert!(second.next_cursor.is_none(), "total is exhausted");
}

/// BITES, at the envelope level. All four refusals in
/// `validate_search_page`, each stated as the smallest input that
/// separates it from the old behaviour.
///
/// Bite check per row, against the code this replaced (`served_from`
/// trusted verbatim, `next_position >= total` the only test):
///
/// - `2 + 2 > 3`: `4 >= 3` ended the walk and reported it complete.
/// - echo 0 for a page requested at 2: accepted silently, and since the
///   successor is `0 + 2 = 2` the walk re-requests position 2 forever.
///
/// The advance rule is a real backstop rather than a restatement: on the
/// "echo that ignores the request" row it catches the same envelope on
/// its own (`0 + 2 <= 2`), so removing EITHER rule leaves that row
/// refused. The echo rule is the strictly stronger of the two - the
/// "moved the window" row advances to 7 and only the echo rule sees it -
/// and it runs first, which is why the advance rule has no row of its own
/// that reaches it through `search_email_ids`. It is exercised here at
/// the function, and this doc says that rather than implying a coverage
/// it does not have.
#[test]
fn a_search_page_envelope_is_validated_before_it_can_end_the_walk() {
    let op = AccountOperation::Search;
    for (case, requested, served_from, served, total) in [
        ("served past the reported total", 0, 2, 2, Some(3)),
        ("served past a zero total", 0, 0, 1, Some(0)),
        ("an echo that ignores the request", 2, 0, 2, None),
        ("an echo that moved the window", 2, 5, 2, Some(50)),
    ] {
        let error =
            validate_search_page(requested, served_from, served, total, op).expect_err(case);
        assert!(
            matches!(
                error.kind(),
                bifrost_types::AccountErrorKind::Protocol(
                    bifrost_types::ProtocolErrorKind::ContractViolation
                )
            ),
            "{case} must be a ProviderContractViolation, got {:?}",
            error.kind()
        );
    }

    // An EMPTY page is exempt from all three content rules: it carries no
    // first id for `position` to index and it terminates the walk anyway.
    // Refusing it here would turn every ordinary end-of-list into an
    // error.
    assert_eq!(
        validate_search_page(4, 4, 0, None, op).expect("an empty page is a legitimate ending"),
        4
    );
    assert_eq!(
        validate_search_page(4, 99, 0, Some(4), op).expect("so is an empty page past the end"),
        99
    );

    // The controls: conforming envelopes still produce a successor.
    assert_eq!(
        validate_search_page(0, 0, 2, Some(9), op).expect("valid first page"),
        2
    );
    assert_eq!(
        validate_search_page(2, 2, 2, Some(4), op).expect("valid continuation"),
        4
    );
    assert_eq!(
        validate_search_page(2, 2, 1, None, op).expect("valid, total-less continuation"),
        3
    );
}

/// BITES end to end, and covers the case `reference/jmap/paging.md`
/// "Envelope validation" names detectable: a server that omits `total` and IGNORES
/// `position` re-serves its first page forever, and the walk never
/// terminates.
///
/// It is detectable because the `queryState` is pinned. This server
/// answers `q-1` on both pages, so by its own account the result list is
/// one stable finite list - and a stable finite list cannot answer a
/// request for position 2 with the rows that live at position 0.
///
/// Bite check: with the echo rule removed the advance rule still refuses
/// this page (`0 + 2` does not pass 2); with BOTH removed, page two
/// mints `2:2:q-1` again and the caller loops on the same two ids
/// forever, which is precisely the behaviour the reference used to
/// document as unavoidable.
#[tokio::test]
async fn a_server_that_ignores_position_cannot_page_forever() {
    let (primary, foreign, transport) = handles_for(
        PagingTransport::new(vec![
            (vec!["M1", "M2"], None, "q-1"),
            (vec!["M1", "M2"], None, "q-1"),
        ])
        .echoing(0),
    );

    let page = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(
            primary.clone(),
            Arc::clone(&foreign),
        )),
        search_with_limit(2),
    )
    .await
    .expect("first page succeeds");
    let mut resume = search_with_limit(2);
    resume.page_cursor = Some(page.next_cursor.expect("more may remain"));

    let error = search_messages(
        std::sync::Arc::new(crate::sync::registry::Registry::from_test(primary, foreign)),
        resume,
    )
    .await
    .expect_err("a re-served page must not extend the walk");
    assert!(
        matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Protocol(
                bifrost_types::ProtocolErrorKind::ContractViolation
            )
        ),
        "got {:?}",
        error.kind()
    );
    assert_eq!(
        transport.positions(),
        vec![0, 2],
        "the walk did ask for the second page"
    );
}

/// The cursor codec: version, position and an opaque `queryState`
/// round-trip, on the primary account and on a share alike. The state
/// is the payload TAIL, so a state containing the field separator
/// survives verbatim.
#[test]
fn the_search_cursor_round_trips_position_state_and_owner() {
    for owner in [None, Some("shared")] {
        for state in ["q-1", "a:b:c", ""] {
            let encoded = encode_position(42, state, "c0ffee", owner);
            let decoded = decode_position(Some(&encoded), owner, AccountOperation::Search)
                .expect("round-trips");
            assert_eq!(decoded.position, 42);
            assert_eq!(decoded.query_state.as_deref(), Some(state));
            assert_eq!(decoded.criteria.as_deref(), Some("c0ffee"));
        }
    }
}

#[test]
fn search_cursors_have_a_distinct_tag_and_refuse_the_shared_old_tag() {
    for owner in [None, Some("shared")] {
        let encoded = encode_position(42, "q:1", "c0ffee", owner);
        assert_eq!(
            encoded,
            qualify(owner, "search-4:c0ffee:42:q:1".to_string()).into_bytes()
        );
        for payload in ["2:42:q:1", "2:[\"c2\",\"q1\"]", "search-3:42:q:1"] {
            let foreign_or_primary = qualify(owner, payload.to_string()).into_bytes();
            let error = decode_position(Some(&foreign_or_primary), owner, AccountOperation::Search)
                .expect_err("a cursor with the anchored codec's tag must be refused");
            assert_eq!(
                error.kind(),
                &bifrost_types::AccountErrorKind::Request(
                    bifrost_types::RequestErrorKind::Malformed
                )
            );
        }
    }
}

/// A v1 cursor (a bare integer position, no `queryState`) is REFUSED,
/// not silently upgraded: continuing it is exactly the unpinned paging
/// the version bump exists to stop.
#[test]
fn a_v1_search_cursor_is_refused_as_invalid_argument() {
    let error = decode_position(Some(b"7"), None, AccountOperation::Search)
        .expect_err("a v1 cursor must not resume");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    );

    let foreign = super::super::foreign::encode_object("shared", "7").into_bytes();
    let error = decode_position(Some(&foreign), Some("shared"), AccountOperation::Search)
        .expect_err("a foreign v1 cursor must not resume either");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    );
}

/// The owner qualification that landed with the account-mismatch fix
/// still binds: a v2 cursor minted on a share is refused against the
/// primary account, before the wire.
#[test]
fn a_v2_cursor_still_refuses_to_cross_accounts() {
    let cursor = encode_position(3, "q-1", "c0ffee", Some("shared"));
    let error = decode_position(Some(&cursor), Some("primary"), AccountOperation::Search)
        .expect_err("a cursor may not cross accounts");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    );
    // A primary cursor minted before cursors named their account is
    // refused too: it could page whichever account is primary now.
    let legacy = encode_position(3, "q-1", "c0ffee", None);
    decode_position(Some(&legacy), Some("primary"), AccountOperation::Search)
        .expect_err("an unbound cursor may not resume");
}

// A foreign-account hydration must come back in the SAME id namespace
// the foreign inventory minted, or the consumer's follow-up blob read
// and container join both address the primary account.
#[test]
fn rebase_foreign_requalifies_message_memberships_and_blob_ids() {
    let mut id = ObjectId("M1".to_string());
    let mut thread_id = ThreadId("T1".to_string());
    let mut memberships = vec![MembershipScope::Mailbox(MailboxId("inbox".to_string()))];
    let mut attachments = vec![
        MessageAttachment {
            filename: None,
            content_type: None,
            content_id: None,
            inline: false,
            size: None,
            source: AttachmentSource::Blob(BlobHandle {
                id: BlobId("B1".to_string()),
                size: None,
                content_type: None,
                digest: None,
                capabilities: BlobCapabilities {
                    supports_range: false,
                    supports_parallel: false,
                    digest_available_pre_download: false,
                    encoding: BlobEncoding::Raw8Bit,
                },
            }),
            truncated: false,
        },
        MessageAttachment {
            filename: None,
            content_type: None,
            content_id: None,
            inline: false,
            size: Some(6),
            source: AttachmentSource::Inline(Bytes::from_static(b"inline")),
            truncated: false,
        },
    ];

    let registry = crate::sync::registry::test_registry(
        "primary",
        &[bifrost_types::CursorScope::Folder(
            super::super::foreign::encode_foreign_account("acct-9"),
        )],
    );
    qualify_message_ids(
        &mut id,
        Some(&mut thread_id),
        &mut memberships,
        &mut attachments,
        registry.shared_slot("acct-9").expect("share"),
    );

    // Object ids (message, blob) ride the OBJECT namespace, which
    // `open_blob` / `get_stream` decode.
    assert_eq!(id.0, super::super::foreign::encode_object("acct-9", "M1"));
    // The thread id rides the same namespace: it is what the consumer
    // hands to `thread_hydrate` and `MutationTarget::Thread`, and both
    // expand it through an accountId-scoped `Thread/get`.
    assert_eq!(
        thread_id.0,
        super::super::foreign::encode_object("acct-9", "T1")
    );
    assert_eq!(
        match &attachments[0].source {
            AttachmentSource::Blob(blob) => blob.id.0.as_str(),
            _ => panic!("blob attachment must stay blob-backed"),
        },
        super::super::foreign::encode_object("acct-9", "B1")
    );
    assert!(matches!(
        &attachments[1].source,
        AttachmentSource::Inline(bytes) if bytes == &Bytes::from_static(b"inline")
    ));
    // Foreign placement uses inventory's qualified folders and owner tag,
    // keeping the container join and shared-mailbox attribution intact.
    assert_eq!(
        memberships,
        vec![
            MembershipScope::Folder(super::super::foreign::encode_foreign("acct-9", "inbox")),
            MembershipScope::Owner(PrincipalId("acct-9".to_string())),
        ]
    );
}

#[test]
fn attachment_without_a_size_keeps_the_blob_and_reports_it_unknown() {
    let part: EmailBodyPart =
        serde_json::from_value(serde_json::json!({"blobId": "blob-1", "type": "image/png"}))
            .expect("attachment body part deserializes");
    let attachment = attachment_from_part(&part).expect("blob-backed attachment");
    assert_eq!(attachment.size, None);
    assert!(matches!(
        attachment.source,
        AttachmentSource::Blob(BlobHandle { size: None, .. })
    ));
}

#[test]
fn attachment_from_part_fills_cid_and_disposition() {
    let part: EmailBodyPart = serde_json::from_value(serde_json::json!({
        "blobId": "blob-1",
        "size": 42,
        "name": "logo.png",
        "type": "image/png",
        "cid": "logo@example.test",
        "disposition": "inline"
    }))
    .expect("attachment body part deserializes");

    let attachment = attachment_from_part(&part).expect("blob-backed attachment");
    assert_eq!(attachment.filename.as_deref(), Some("logo.png"));
    assert_eq!(attachment.content_type.as_deref(), Some("image/png"));
    assert_eq!(attachment.content_id.as_deref(), Some("logo@example.test"));
    assert!(attachment.inline);
    assert_eq!(attachment.size, Some(42));
    assert!(!attachment.truncated);
    assert!(matches!(
        attachment.source,
        AttachmentSource::Blob(BlobHandle { id, size: Some(42), content_type: Some(content_type), .. })
            if id.0 == "blob-1" && content_type == "image/png"
    ));

    let requested = body_properties();
    assert!(requested.contains(&BodyProperty::Cid));
    assert!(requested.contains(&BodyProperty::Disposition));
}

/// The routing decision behind every thread-keyed door.
///
/// A qualified id names the account that must expand it, the primary
/// included. An unqualified id, or one naming a share that has gone away,
/// resolves to NO account: it is never stripped into a native id some
/// other account could resolve.
#[test]
fn a_thread_id_declares_the_account_that_must_expand_it() {
    let scope =
        bifrost_types::CursorScope::Folder(super::super::foreign::encode_foreign_account("shared"));
    let registry = crate::sync::registry::test_registry("primary", &[scope]);

    let foreign = ThreadId(super::super::foreign::encode_object("shared", "T9"));
    assert_eq!(
        registry.object(&foreign.0).map(|slot| slot.id_str()),
        Some("shared")
    );
    let own = ThreadId(super::super::foreign::encode_object("primary", "T9"));
    assert_eq!(
        registry.object(&own.0).map(|slot| slot.id_str()),
        Some("primary")
    );
    assert!(registry.object("T9").is_none());
    let departed = ThreadId(super::super::foreign::encode_object("revoked", "T9"));
    assert!(registry.object(&departed.0).is_none());
}

/// The qualification round-trip a thread-keyed door performs: qualify
/// at the projection site, decode at the door, and the wire id is the
/// native id the owning account issued.
#[test]
fn a_qualified_thread_id_round_trips_to_its_native_wire_form() {
    let qualified = super::super::foreign::encode_object("shared", "T9");
    let registry = crate::sync::registry::test_registry(
        "primary",
        &[bifrost_types::CursorScope::Folder(
            super::super::foreign::encode_foreign_account("shared"),
        )],
    );
    let slot = registry.object(&qualified).expect("held share");
    assert_eq!(slot.wire(&qualified), "T9");
    // Byte-stable: re-qualifying the decoded native id reproduces it.
    assert_eq!(
        super::super::foreign::encode_object("shared", slot.wire(&qualified)),
        qualified
    );
    // The primary's own thread id strips on the primary route alike.
    let own = super::super::foreign::encode_object("primary", "T9");
    assert_eq!(registry.primary.wire(&own), "T9");
}

/// A thread target answers the cross-account question the same way a
/// message target does. Before this, threads asserted primary
/// ownership unconditionally, so a foreign thread paired with a bare
/// primary container passed the guard.
#[test]
fn a_thread_target_and_its_container_must_name_the_same_account() {
    let foreign_thread = MutationTarget::Thread(ThreadId(super::super::foreign::encode_object(
        "shared", "T9",
    )));
    let foreign_container = ContainerId(super::super::foreign::encode_foreign("shared", "inbox").0);
    let primary_container = ContainerId(pq("inbox"));

    assert!(
        cross_account_container(
            &foreign_thread,
            &foreign_container,
            AccountOperation::BulkMove
        )
        .is_ok()
    );
    let err = cross_account_container(
        &foreign_thread,
        &primary_container,
        AccountOperation::BulkMove,
    )
    .expect_err("a foreign thread cannot be filed into a primary mailbox id");
    assert_eq!(
        err.kind(),
        &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    );

    // The mirror case: a primary thread and a foreign container.
    let primary_thread = MutationTarget::Thread(ThreadId(pq("T9")));
    assert!(
        cross_account_container(
            &primary_thread,
            &primary_container,
            AccountOperation::BulkMove
        )
        .is_ok()
    );
    assert!(
        cross_account_container(
            &primary_thread,
            &foreign_container,
            AccountOperation::BulkMove
        )
        .is_err()
    );
    // A container naming no account is not found, not another account's.
    let err = cross_account_container(
        &primary_thread,
        &ContainerId("inbox".to_string()),
        AccountOperation::BulkMove,
    )
    .expect_err("an unqualified container names no account");
    assert_eq!(
        err.kind(),
        &bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Mailbox)
    );
}

// A primary id names the primary account and strips to its native form.
#[test]
fn primary_hydration_ids_name_the_primary_account() {
    let route = super::super::hydrate::route_for_id(
        &ObjectId(pq("M1")),
        &crate::sync::registry::test_registry("primary", &[]),
    );
    assert_eq!(route, super::super::hydrate::HydrationRoute::Primary);
    assert_eq!(super::super::foreign::native_object(&pq("M1")), "M1");
}

fn full_rights() -> serde_json::Value {
    serde_json::json!({
        "mayReadItems": true,
        "mayAddItems": true,
        "mayRemoveItems": true,
        "maySetSeen": true,
        "maySetKeywords": true,
        "mayCreateChild": true,
        "mayRename": true,
        "mayDelete": true,
        "maySubmit": true,
    })
}

#[test]
fn foreign_mailbox_projects_as_shared_namespaced_container() {
    let container = container_from_mailbox(
        mailbox_json("mbx-12", Some("mbx-1"), full_rights()),
        "acct-9",
        true,
        Some("owner@example.test"),
    )
    .expect("container");

    assert_eq!(container.namespace, ContainerNamespace::Shared);
    assert_eq!(container.owner_email.as_deref(), Some("owner@example.test"));
    assert_eq!(
        container.owner,
        Some(bifrost_types::PrincipalId("acct-9".to_string()))
    );
    // `native_id` is the per-account namespaced form (what the cursor
    // scope keys on); `owner_local_id` is the bare mailbox id.
    assert_eq!(
        container.native_id(),
        super::super::foreign::encode_foreign("acct-9", "mbx-12").0
    );
    assert_eq!(container.owner_local_id.as_deref(), Some("mbx-12"));
    // The parent is re-encoded in the same namespace, so a foreign child
    // never points at a same-id primary mailbox.
    assert_eq!(
        container.parent,
        Some(ContainerId(
            super::super::foreign::encode_foreign("acct-9", "mbx-1").0
        ))
    );
    // JMAP rights still project (they already did) and JMAP folders
    // carry no content class.
    assert_eq!(
        container.rights.as_ref().and_then(|r| r.may_submit),
        Some(true)
    );
    assert!(container.content_class.is_none());
}

/// The container's `native_id` must be byte-identical to the
/// `MembershipScope::Folder` qualification the foreign inventory and
/// hydration stamp on the same mailbox - that identity is the join
/// key between a message's membership and its container. (The
/// share's SYNC scope is coarser: one account-level `Folder` scope
/// per account, pinned in `factory.rs`.)
#[test]
fn foreign_container_native_id_matches_qualified_membership() {
    let container = container_from_mailbox(
        mailbox_json("mbx-12", None, full_rights()),
        "acct-9",
        true,
        None,
    )
    .expect("container");
    let mut memberships = vec![bifrost_types::MembershipScope::Mailbox(
        bifrost_types::MailboxId("mbx-12".to_string()),
    )];
    super::super::inventory::qualify_memberships(&mut memberships, "acct-9", true);
    assert!(
        memberships.contains(&bifrost_types::MembershipScope::Folder(
            bifrost_types::FolderId(container.native_id().to_string())
        )),
        "container {:?} does not join the qualified memberships {memberships:?}",
        container.native_id()
    );
}

/// A primary mailbox stays personal but names its account like any other:
/// its id and parent are byte-equal to the memberships inventory stamps on
/// the primary's messages.
#[test]
fn primary_mailbox_stays_personal_and_names_its_account() {
    let container = container_from_mailbox(
        mailbox_json("mbx-12", Some("mbx-1"), full_rights()),
        "primary",
        false,
        None,
    )
    .expect("container");
    assert_eq!(container.namespace, ContainerNamespace::Personal);
    assert!(container.owner.is_none());
    assert!(container.owner_email.is_none());
    assert!(container.owner_local_id.is_none());
    let q = |native| super::super::foreign::encode_foreign("primary", native).0;
    assert_eq!(container.native_id(), q("mbx-12"));
    assert_eq!(container.parent, Some(ContainerId(q("mbx-1"))));
    let mut memberships = vec![bifrost_types::MembershipScope::Mailbox(
        bifrost_types::MailboxId("mbx-12".to_string()),
    )];
    super::super::inventory::qualify_memberships(&mut memberships, "primary", false);
    assert_eq!(
        memberships,
        vec![bifrost_types::MembershipScope::Mailbox(
            bifrost_types::MailboxId(container.native_id().to_string())
        )]
    );
}

// -- owner-email resolution (the two-level RFC 9670 gate) ------------

#[test]
fn owner_email_plan_prefers_principal_over_name() {
    // A present principal id always routes through `Principal/get`
    // first, even when the account name looks like an address.
    assert_eq!(
        owner_email_plan(Some(("p-1", None)), "shared@example.test"),
        OwnerEmailPlan::FromPrincipal {
            principal_id: "p-1".to_string(),
            directory: None,
            name_fallback: Some("shared@example.test".to_string()),
        }
    );
    assert_eq!(
        owner_email_plan(None, "shared@example.test"),
        OwnerEmailPlan::FromName("shared@example.test".to_string())
    );
    assert_eq!(
        owner_email_plan(None, "Shared Mailbox"),
        OwnerEmailPlan::Skip
    );
}

#[test]
fn unresolvable_principal_degrades_to_the_name_instead_of_blanking() {
    // A principal the server answers for and does not know leaves
    // nothing authoritative, so the plan carries the parsed session
    // name to degrade to. (Only `PrincipalEmail::Absent` actually
    // consumes it; a failed lookup does not.)
    let plan = owner_email_plan(Some(("p-unreadable", None)), "shared@example.test");
    let OwnerEmailPlan::FromPrincipal { name_fallback, .. } = plan else {
        panic!("a present principal id must plan a principal lookup");
    };
    assert_eq!(name_fallback.as_deref(), Some("shared@example.test"));
}

#[test]
fn account_name_must_parse_as_an_address_not_merely_contain_an_at() {
    // RFC 8620 Account.name is a user-facing label. Sniffing for
    // '@' stored display-name forms wholesale as owner addresses.
    assert_eq!(
        account_name_as_address("shared@example.test").as_deref(),
        Some("shared@example.test")
    );
    assert_eq!(
        account_name_as_address("  shared@example.test  ").as_deref(),
        Some("shared@example.test"),
        "surrounding whitespace is trimmed, not a rejection"
    );

    for rejected in [
        "Support <support@example.com>",
        "Shared Mailbox",
        "Ada Lovelace ada@example.test",
        "@example.test",
        "ada@",
        "ada@@example.test",
        "ada@localhost",
        "ada@.example.test",
        "ada@example.",
        "\"quoted\"@example.test",
        "a@b.test, c@d.test",
        "",
        "   ",
    ] {
        assert_eq!(
            account_name_as_address(rejected),
            None,
            "{rejected:?} must not be treated as an owner address"
        );
    }
}

#[test]
fn a_display_name_account_never_becomes_a_fallback() {
    // The plan for an account whose name is a display string must
    // carry no fallback at all, so a completed-but-empty lookup
    // resolves to nothing rather than to a label.
    assert_eq!(
        owner_email_plan(Some(("p-1", None)), "Support <support@example.com>"),
        OwnerEmailPlan::FromPrincipal {
            principal_id: "p-1".to_string(),
            directory: None,
            name_fallback: None,
        }
    );
    assert_eq!(
        owner_email_plan(None, "Support <support@example.com>"),
        OwnerEmailPlan::Skip
    );
}

#[test]
fn only_a_completed_lookup_permits_the_name_fallback() {
    // The rule the resolver applies, stated directly: `Absent`
    // (the server answered, no address) may degrade to the parsed
    // name; `Unavailable` (no answer) must not, or a transient
    // failure overwrites real ownership with a guess.
    let fallback = || Some("shared@example.test".to_string());
    assert_eq!(
        owner_email_from_lookup(
            PrincipalEmail::Resolved("owner@example.test".into()),
            fallback()
        )
        .as_deref(),
        Some("owner@example.test"),
        "an authoritative answer always wins over the name"
    );
    assert_eq!(
        owner_email_from_lookup(PrincipalEmail::Absent, fallback()).as_deref(),
        Some("shared@example.test"),
        "a completed lookup with no address may degrade to the name"
    );
    assert_eq!(
        owner_email_from_lookup(PrincipalEmail::Unavailable, fallback()),
        None,
        "a failed lookup must not be papered over with the account name"
    );
    assert_eq!(
        owner_email_from_lookup(PrincipalEmail::Absent, None),
        None,
        "and with no parseable name there is nothing to degrade to"
    );
}

#[test]
fn unresolvable_principal_without_an_address_name_has_nothing_to_fall_back_to() {
    // A non-address name is not an email and must never be guessed
    // into one; the fallback stays empty and the account resolves to
    // no owner email at all.
    assert_eq!(
        owner_email_plan(Some(("p-unreadable", None)), "Shared Mailbox"),
        OwnerEmailPlan::FromPrincipal {
            principal_id: "p-unreadable".to_string(),
            directory: None,
            name_fallback: None,
        }
    );
}

fn gate_session(with_principals_capability: bool) -> crate::core::session::Session {
    let mut capabilities = serde_json::json!({
        "urn:ietf:params:jmap:core": {
            "maxSizeUpload": 50000000,
            "maxConcurrentUpload": 4,
            "maxSizeRequest": 10000000,
            "maxConcurrentRequests": 4,
            "maxCallsInRequest": 16,
            "maxObjectsInGet": 500,
            "maxObjectsInSet": 500,
            "collationAlgorithms": []
        },
    });
    if with_principals_capability {
        capabilities["urn:ietf:params:jmap:principals"] = serde_json::json!({});
    }
    serde_json::from_value(serde_json::json!({
        "capabilities": capabilities,
        "accounts": {
            "acct-owner": {
                "name": "Shared Mailbox",
                "isPersonal": false,
                "isReadOnly": false,
                "accountCapabilities": {
                    "urn:ietf:params:jmap:principals:owner": {
                        "accountIdForPrincipal": "acct-principals",
                        "principalId": "p-owner"
                    }
                }
            },
            "acct-name": {
                "name": "shared@example.test",
                "isPersonal": false,
                "isReadOnly": false,
                "accountCapabilities": {}
            },
            "acct-plain": {
                "name": "Shared Mailbox",
                "isPersonal": false,
                "isReadOnly": false,
                "accountCapabilities": {}
            }
        },
        "primaryAccounts": {},
        "username": "user@example.test",
        "apiUrl": "https://example.test/jmap/",
        "downloadUrl": "https://example.test/jmap/download/{accountId}/{blobId}/{name}",
        "uploadUrl": "https://example.test/jmap/upload/{accountId}/",
        "eventSourceUrl": "https://example.test/jmap/es/",
        "state": "s1"
    }))
    .expect("gate session deserializes")
}

#[test]
fn session_without_principals_capability_plans_nothing() {
    // Level ONE of the gate: no session principals capability means no
    // resolution at all - INCLUDING the name fallback. Resolving from
    // the account name here would populate emails where the legacy
    // behavior left them NULL.
    let session = gate_session(false);
    let acct_owner = "acct-owner".to_string();
    let acct_name = "acct-name".to_string();
    let ids = vec![&acct_owner, &acct_name];
    assert!(owner_email_plans(&session, &ids).is_empty());
}

#[test]
fn session_with_principals_capability_plans_per_account() {
    let session = gate_session(true);
    let acct_owner = "acct-owner".to_string();
    let acct_name = "acct-name".to_string();
    let acct_plain = "acct-plain".to_string();
    let acct_unknown = "acct-unknown".to_string();
    let ids = vec![&acct_owner, &acct_name, &acct_plain, &acct_unknown];
    let plans = owner_email_plans(&session, &ids);
    assert_eq!(
        plans,
        vec![
            (
                "acct-owner".to_string(),
                // "Shared Mailbox" is not address-shaped, so this
                // account has no name to degrade to.
                OwnerEmailPlan::FromPrincipal {
                    principal_id: "p-owner".to_string(),
                    directory: Some("acct-principals".to_string()),
                    name_fallback: None,
                }
            ),
            (
                "acct-name".to_string(),
                OwnerEmailPlan::FromName("shared@example.test".to_string())
            ),
            ("acct-plain".to_string(), OwnerEmailPlan::Skip),
            // `acct-unknown` is absent from the session and yields no
            // plan at all (fail-soft: absent, never an error).
        ]
    );
}

#[test]
fn importance_high_sets_keyword_others_clear() {
    // High -> set `$important`; Normal/Low -> clear it. One keyword op,
    // never an expand-into-two.
    assert!(importance_sets_important_keyword(Importance::High));
    assert!(!importance_sets_important_keyword(Importance::Normal));
    assert!(!importance_sets_important_keyword(Importance::Low));
}

fn sending_rows(rows: &[(&str, &str)]) -> IdentityListing {
    IdentityListing {
        rows: rows
            .iter()
            .map(|(id, email)| SendingIdentity {
                id: (*id).to_string(),
                name: Some(format!("name-{id}")),
                email: (*email).to_string(),
            })
            .collect(),
        unreadable: false,
    }
}

fn compose(
    rows: &IdentityListing,
    selected: Option<&str>,
    from: Option<&str>,
    rule: AuthorRule,
    hint: Option<&str>,
) -> Result<(String, String), &'static str> {
    resolve_compose_identity(
        rows,
        selected,
        from.map(bifrost_types::Address::bare),
        rule,
        hint.as_slice(),
    )
    .map(|(id, from)| (id.as_str().to_string(), from.address))
}

#[test]
fn covering_identity_covers_the_whole_author_list_before_ranking() {
    // The exact row for alice does not cover bob; the wildcard covers both.
    let rows = sending_rows(&[("a", "alice@example.test"), ("w", "*@example.test")]);
    let picked = covering_identity(&rows.rows, &["alice@example.test", "bob@example.test"]);
    assert_eq!(picked.map(|row| row.id.as_str()), Some("w"));
    // A bare `*` identity is a wildcard even for a literal-star author; a
    // quoted `"*"` identity is that literal mailbox and ranks exact.
    let rows = sending_rows(&[("w", "*@example.test")]);
    assert_eq!(
        identity_covers("*@example.test", "*@example.test"),
        Some(true)
    );
    let picked = covering_identity(&rows.rows, &["*@example.test"]);
    assert_eq!(picked.map(|row| row.id.as_str()), Some("w"));
    let rows = sending_rows(&[("a", "*@example.test"), ("z", "\"*\"@example.test")]);
    let picked = covering_identity(&rows.rows, &["*@example.test"]);
    assert_eq!(picked.map(|row| row.id.as_str()), Some("z"));
    // A single author prefers exact over wildcard, whatever the row order
    // and even when the wildcard has the lower id.
    let rows = sending_rows(&[("a", "*@EXAMPLE.test"), ("z", "alice@example.test")]);
    let picked = covering_identity(&rows.rows, &["alice@example.test"]);
    assert_eq!(picked.map(|row| row.id.as_str()), Some("z"));
    assert!(covering_identity(&rows.rows, &[]).is_none());
    assert!(covering_identity(&rows.rows, &["alice@other.test"]).is_none());
}

#[test]
fn a_quoted_local_part_is_the_same_mailbox_as_its_bare_spelling() {
    // RFC 5322 section 3.4.1: `"alias"@x` and `alias@x` are one local part.
    // bifrost-mime keeps the raw From as written, quotes included.
    assert_eq!(
        identity_covers("alias@example.test", "\"alias\"@example.test"),
        Some(false)
    );
    assert_eq!(
        identity_covers("\"alias\"@example.test", "alias@example.test"),
        Some(false)
    );
    // Case is still the receiving host's to judge, and a local part that is
    // not a whole quoted-string is no match for the unquoted one.
    assert_eq!(
        identity_covers("alias@example.test", "\"Alias\"@example.test"),
        None
    );
    assert_eq!(identity_covers("alias@example.test", "garbled"), None);
    let rows = sending_rows(&[("m", "me@example.test"), ("a", "alias@example.test")]);
    let authors = raw_authors(b"From: Alias <\"alias\"@example.test>\r\n\r\n").expect("from");
    assert_eq!(authors, vec!["\"alias\"@example.test".to_string()]);
    assert_eq!(
        resolve_fixed_author_identity(&rows, Some(&authors), None, &["me@example.test"])
            .map(crate::core::id::Id::into_string),
        Ok("a".to_string())
    );
}

#[test]
fn default_identity_never_guesses_by_order() {
    let rows = sending_rows(&[
        ("b", "billing@example.test"),
        ("m", "me@example.test"),
        ("w", "*@example.test"),
    ]);
    // A login address typed in another case still names its identity.
    assert_eq!(
        default_identity(&rows, &["ME@example.test"]).unwrap().id,
        "m"
    );
    // Two identities differing only in case: a hint spelled exactly as one
    // names it, a hint in a third spelling tells them apart no more.
    let cased = sending_rows(&[("u", "Sales@example.test"), ("l", "sales@example.test")]);
    assert_eq!(
        default_identity(&cased, &["sales@example.test"])
            .unwrap()
            .id,
        "l"
    );
    assert!(default_identity(&cased, &["SALES@example.test"]).is_err());
    // An exact mailbox match is not lost to a quoted spelling that only
    // folds to the same case.
    let quoted = sending_rows(&[
        ("u", "Sales@example.test"),
        ("q", "\"sales\"@example.test"),
        ("b", "billing@example.test"),
    ]);
    assert_eq!(
        default_identity(&quoted, &["Sales@example.test", "billing@example.test"])
            .unwrap()
            .id,
        "u"
    );
    // A later hint's exact mailbox beats an earlier hint's folded match.
    let folded = sending_rows(&[("q", "\"sales\"@example.test"), ("m", "me@example.test")]);
    assert_eq!(
        default_identity(&folded, &["Sales@example.test", "me@example.test"])
            .unwrap()
            .id,
        "m"
    );
    assert!(default_identity(&rows, &[]).is_err());
    assert!(default_identity(&rows, &["nobody@example.test"]).is_err());
    // A login address with no identity yields to the next discovered
    // address, the Principal's own.
    assert_eq!(
        default_identity(&rows, &["login@example.test", "me@example.test"])
            .unwrap()
            .id,
        "m"
    );
    // The one concrete identity of an account is its default.
    let rows = sending_rows(&[("w", "*@example.test"), ("s", "shared@example.test")]);
    assert_eq!(default_identity(&rows, &[]).unwrap().id, "s");
    // Two rows for the hinted address are ambiguous, not a lowest-id pick.
    let rows = sending_rows(&[("m1", "me@example.test"), ("m2", "me@example.test")]);
    assert!(default_identity(&rows, &["me@example.test"]).is_err());
    // Only a local part of exactly `*` is a wildcard.
    let rows = sending_rows(&[("o", "ops*alerts@example.test")]);
    assert_eq!(default_identity(&rows, &[]).unwrap().id, "o");
    // An unreadable row might be the user's own identity, so the remaining
    // alias is not provably the only one, and a hint naming the alias
    // proves nothing either: the unreadable row could carry the same address.
    let mut rows = sending_rows(&[("a", "alias@example.test")]);
    rows.unreadable = true;
    assert!(default_identity(&rows, &[]).is_err());
    assert!(default_identity(&rows, &["alias@example.test"]).is_err());
    // A hint that is not an address names nothing; the next one is tried.
    let rows = sending_rows(&[("b", "billing@example.test"), ("m", "me@example.test")]);
    assert_eq!(
        default_identity(&rows, &["opaque-login", "me@example.test"])
            .unwrap()
            .id,
        "m"
    );
}

#[test]
fn an_identity_row_without_one_addr_spec_is_unreadable() {
    let rows = identity_rows(serde_json::json!([
        {"id": "i0", "name": "Shared", "email": "shared@example.test"},
        {"id": "i1", "email": "garbled"},
        {"id": "i2", "email": "user@"},
        {"id": "i3", "email": "a..b@example.test"},
        {"id": "i4"},
        {"id": "", "email": "blank-id@example.test"},
        {"id": "i5", "email": "*@example.test"},
        {"id": "i6", "email": "\"quoted\"@example.test"},
    ]));
    let read = rows
        .iter()
        .map(|row| SendingIdentity::from_row(row).map(|row| row.id))
        .collect::<Vec<_>>();
    assert_eq!(
        read,
        vec![
            Some("i0".to_string()),
            None,
            None,
            None,
            None,
            None,
            Some("i5".to_string()),
            Some("i6".to_string()),
        ]
    );
    // An unaddressable email is never a wildcard: the old check read any
    // `@`-less email as one.
    let garbled = SendingIdentity {
        id: "g".into(),
        name: None,
        email: "garbled".into(),
    };
    assert_eq!(identity_covers(&garbled.email, "me@example.test"), None);
}

#[test]
fn sole_concrete_mailbox_names_one_mailbox_or_none() {
    let rows = sending_rows(&[("a", "Me@example.test"), ("b", "Me@EXAMPLE.test")]);
    assert_eq!(
        sole_concrete_mailbox(&rows).map(|address| address.address),
        Some("Me@example.test".to_string())
    );
    let rows = sending_rows(&[("a", "me@example.test"), ("w", "*@example.test")]);
    assert_eq!(
        sole_concrete_mailbox(&rows).map(|address| address.address),
        Some("me@example.test".to_string())
    );
    let rows = sending_rows(&[("a", "me@example.test"), ("b", "other@example.test")]);
    assert!(sole_concrete_mailbox(&rows).is_none());
    let mut rows = sending_rows(&[("a", "me@example.test")]);
    rows.unreadable = true;
    assert!(sole_concrete_mailbox(&rows).is_none());
    assert!(sole_concrete_mailbox(&sending_rows(&[("w", "*@example.test")])).is_none());
}

#[test]
fn personal_send_keeps_its_author_and_associates_the_covering_identity() {
    let rows = sending_rows(&[("m", "me@example.test"), ("a", "alias@example.test")]);
    let keep = AuthorRule::Keep;
    let hint = Some("me@example.test");
    assert_eq!(
        compose(&rows, None, Some("alias@example.test"), keep, hint),
        Ok(("a".into(), "alias@example.test".into()))
    );
    // Neither identity nor From: the default identity supplies both.
    assert_eq!(
        compose(&rows, None, None, keep, hint),
        Ok(("m".into(), "me@example.test".into()))
    );
    // An unlisted author is associated with the default and kept for the
    // server to judge.
    assert_eq!(
        compose(&rows, None, Some("unlisted@example.test"), keep, hint),
        Ok(("m".into(), "unlisted@example.test".into()))
    );
    // An explicit identity wins, and an explicit author stays on the wire.
    assert_eq!(
        compose(&rows, Some("a"), Some("me@example.test"), keep, hint),
        Ok(("a".into(), "me@example.test".into()))
    );
    assert_eq!(
        compose(&rows, Some("a"), None, keep, hint),
        Ok(("a".into(), "alias@example.test".into()))
    );
    assert_eq!(
        compose(&rows, Some("gone"), None, keep, hint),
        Err("the selected sending identity is not on this account")
    );
    // A selected identity that exists but whose row is unreadable says so.
    let unreadable = IdentityListing {
        rows: Vec::new(),
        unreadable: true,
    };
    assert_eq!(
        compose(&unreadable, Some("gone"), None, keep, hint),
        Err("the selected sending identity has no usable email address")
    );
    // A wildcard identity cannot invent an author.
    let rows = sending_rows(&[("w", "*@example.test")]);
    assert!(compose(&rows, Some("w"), None, keep, hint).is_err());
}

#[test]
fn on_behalf_of_keeps_the_consumer_author_and_picks_the_identity_covering_it() {
    // The shared mailbox holds two identities. The consumer's From selects
    // the covering one instead of whichever the server listed first.
    let rows = sending_rows(&[("s", "support@example.test"), ("b", "billing@example.test")]);
    let keep = AuthorRule::Keep;
    assert_eq!(
        compose(&rows, None, Some("billing@example.test"), keep, None),
        Ok(("b".into(), "billing@example.test".into()))
    );
    // No From and two identities: ambiguous, refused before any write.
    assert!(compose(&rows, None, None, keep, None).is_err());
    let rows = sending_rows(&[("s", "support@example.test")]);
    assert_eq!(
        compose(&rows, None, None, keep, None),
        Ok(("s".into(), "support@example.test".into()))
    );
    // An author the mailbox lists no identity for stays on the wire; the
    // server answers forbiddenFrom if it does not permit it.
    assert_eq!(
        compose(&rows, None, Some("author@example.test"), keep, None),
        Ok(("s".into(), "author@example.test".into()))
    );
}

#[test]
fn send_as_forces_the_mailbox_author_over_an_uncovered_from() {
    let force = AuthorRule::Force;
    let rows = sending_rows(&[("b", "billing@example.test")]);
    // `SendAs::As` overrides the caller's From (typically the user's own
    // address) with the mailbox.
    assert_eq!(
        compose(&rows, None, Some("me@example.test"), force, None),
        Ok(("b".into(), "billing@example.test".into()))
    );
    // A covered From selects among the mailbox's identities.
    let two = sending_rows(&[("b", "billing@example.test"), ("s", "support@example.test")]);
    assert_eq!(
        compose(&two, None, Some("support@example.test"), force, None),
        Ok(("s".into(), "support@example.test".into()))
    );
    assert!(compose(&two, None, Some("me@example.test"), force, None).is_err());
    assert_eq!(
        compose(&rows, None, None, force, None),
        Ok(("b".into(), "billing@example.test".into()))
    );
    // A selected concrete identity overrides the consumer address.
    assert_eq!(
        compose(&rows, Some("b"), Some("other@example.test"), force, None),
        Ok(("b".into(), "billing@example.test".into()))
    );
    // A wildcard never lets the caller's address through as the author:
    // the user's own address in the mailbox's domain is not the mailbox.
    let rows = sending_rows(&[("w", "*@example.test")]);
    assert!(compose(&rows, None, Some("me@example.test"), force, None).is_err());
    assert!(compose(&rows, Some("w"), Some("me@example.test"), force, None).is_err());
    let rows = sending_rows(&[("w", "*@example.test"), ("s", "support@example.test")]);
    assert_eq!(
        compose(&rows, None, Some("me@example.test"), force, None),
        Ok(("s".into(), "support@example.test".into()))
    );
    // A bare `*` identity is a wildcard even for a literal-star From, so a
    // wildcard with a lower id never hides the concrete `"*"` mailbox.
    let rows = sending_rows(&[
        ("a", "*@example.test"),
        ("z", "\"*\"@example.test"),
        ("y", "other@example.test"),
    ]);
    assert_eq!(
        compose(&rows, None, Some("*@example.test"), force, None),
        Ok(("z".into(), "\"*\"@example.test".into()))
    );
}

#[test]
fn fixed_author_identity_follows_a_completely_parsed_from() {
    let rows = sending_rows(&[("m", "me@example.test"), ("a", "alias@example.test")]);
    let authors = ["alias@example.test".to_string()];
    let hint = &["me@example.test"][..];
    assert_eq!(
        resolve_fixed_author_identity(&rows, Some(&authors), None, hint)
            .map(crate::core::id::Id::into_string),
        Ok("a".to_string())
    );
    assert_eq!(
        resolve_fixed_author_identity(&rows, None, None, hint)
            .map(crate::core::id::Id::into_string),
        Ok("m".to_string())
    );
    assert!(resolve_fixed_author_identity(&rows, None, None, &[]).is_err());
    // Two authors no identity covers together: the single Sender names the
    // transmitting mailbox.
    let authors = ["x@one.test".to_string(), "y@two.test".to_string()];
    assert_eq!(
        resolve_fixed_author_identity(&rows, Some(&authors), Some("alias@example.test"), &[])
            .map(crate::core::id::Id::into_string),
        Ok("a".to_string())
    );
}

fn identity_rows(json: serde_json::Value) -> Vec<crate::identity::Identity> {
    serde_json::from_value(json).expect("identity rows deserialize")
}

/// The authenticated user's address in the send tests: it matches the
/// stub's `identity-primary` row, so a personal send that names no identity
/// resolves that row as its default.
const TEST_SELF_ADDRESS: &str = "identity@example.test";

// Shadow the glob-imported send doors so every send test runs with the
// personal hint the account layer passes in production.
fn send_message(
    mail: SubmissionAccount,
    max_delayed_send: usize,
    foreign: Option<ForeignSubmission>,
    request: bifrost_types::SendRequest,
) -> bifrost_types::AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    let hints = if foreign.is_none() {
        vec![TEST_SELF_ADDRESS.to_string()]
    } else {
        Vec::new()
    };
    super::submission::send_message(mail, max_delayed_send, foreign, hints, request)
}

fn send_raw_message(
    mail: SubmissionAccount,
    raw: Bytes,
    save_to_sent: Option<bool>,
) -> bifrost_types::AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    super::submission::send_raw_message(
        mail,
        raw,
        save_to_sent,
        vec![TEST_SELF_ADDRESS.to_string()],
    )
}

fn raw_authors(raw: &[u8]) -> Option<Vec<String>> {
    raw_header_addresses(raw, "from")
}

#[test]
fn raw_authors_needs_a_complete_from() {
    assert_eq!(
        raw_header_addresses(
            b"From: a@one.test, b@two.test\nSender: d@x.test\n\n",
            "sender"
        ),
        Some(vec!["d@x.test".to_string()])
    );
    assert_eq!(
        raw_authors(
            b"From: A <a@example.test>, b@example.test\r\nSubject: x\r\n\r\nFrom: c@x.test"
        ),
        Some(vec![
            "a@example.test".to_string(),
            "b@example.test".to_string()
        ])
    );
    assert_eq!(raw_authors(b"Subject: x\n\nFrom: c@example.test"), None);
    // An LF message ends its headers at the first bare blank line, even
    // when the body later holds a CRLF blank line after a From-like line.
    assert_eq!(
        raw_authors(b"Subject: x\n\nFrom: c@example.test\r\n\r\nmore"),
        None
    );
    // One unparseable mailbox makes the whole list unknown, not a shorter
    // list that would rank a covering identity on partial evidence.
    assert_eq!(
        raw_authors(b"From: a@example.test, <not an address\r\n\r\nbody"),
        None
    );
    assert_eq!(raw_authors(b"raw message"), None);
}

/// In-process JMAP server for the send commit paths. It records each
/// method call and can refuse a submission, refuse an unsend, omit the
/// linked Email, or fail the post-send state probe.
#[derive(Clone)]
struct SendTransport {
    requests: Arc<std::sync::Mutex<Vec<Vec<serde_json::Value>>>>,
    submission_seen: Arc<std::sync::atomic::AtomicBool>,
    submission_reply: Option<&'static str>,
    cleanup_reply: Option<&'static str>,
    /// Guarded cleanup destroys still to be answered `stateMismatch`, as if
    /// another writer moved the Email state after the refused send.
    cleanup_mismatches: Arc<std::sync::atomic::AtomicUsize>,
    /// The `Email/changes` list (`updated` or `destroyed`) naming the
    /// created Email; `None` reports only an unrelated Email updated.
    cleanup_touched: Option<&'static str>,
    /// A rival sends at a cleanup mismatch or source retirement: from then on
    /// the eligibility query finds its submission.
    cleanup_rival: bool,
    /// `Email/changes` from the create state answers a first page with
    /// `hasMoreChanges` that names only an unrelated Email.
    cleanup_paged: bool,
    /// The `limit` an `EmailSubmission/query` answer reports, if any.
    submission_query_limit: Option<usize>,
    fail_submission: bool,
    fail_cancel: bool,
    /// Answer a submission update with neither `updated` nor `notUpdated`.
    omit_cancel: bool,
    /// The SetError type a `fail_cancel` refusal carries.
    cancel_error: &'static str,
    /// The `emailId` a created submission echoes back, if any.
    submission_echo: Option<&'static str>,
    /// The ids an `EmailSubmission/query` matches.
    submission_query_ids: Vec<&'static str>,
    /// Guarded submission creates still to be answered `stateMismatch`, as
    /// if another writer moved the EmailSubmission state first.
    create_mismatches: Arc<std::sync::atomic::AtomicUsize>,
    /// Whether that other writer submitted this very draft: once a
    /// mismatch was served, the eligibility query finds its submission.
    mismatch_is_rival_send: bool,
    rival_sent: Arc<std::sync::atomic::AtomicBool>,
    fail_probe_after_submission: bool,
    missing_email: bool,
    draft_keywords: Option<serde_json::Value>,
    draft_from_fields: Vec<&'static str>,
    implicit_email_state: Option<&'static str>,
    /// How the implicit Email/set (emitted only while
    /// `implicit_email_state` is set) answers for the Email: `"applied"`,
    /// `"refused"` (`notUpdated` / `notDestroyed`), `"unanswered"` (the id
    /// omitted), `"notfound"` (`notUpdated` / `notDestroyed` with
    /// `notFound`) or `"method"` (a method-level `forbidden`).
    implicit_answer: &'static str,
    /// Replace the `oldState` the implicit Email/set reports.
    implicit_old_state: Option<&'static str>,
    /// Answer a submission create with this HTTP status for the whole
    /// request.
    create_http_status: Option<u16>,
    /// Replace the `EmailSubmission/get` answer's `list` and `notFound`.
    submission_get: Option<(serde_json::Value, serde_json::Value)>,
    /// A concurrent writer that moves the submission state just before
    /// this client's first guarded cancel lands.
    race: Option<Arc<std::sync::Mutex<SubmissionRace>>>,
    /// Every uploaded body, byte for byte.
    uploads: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// Replace the `Identity/get` rows (every account, every read).
    identity_rows: Option<serde_json::Value>,
    /// The `maxObjectsInGet` an `ids: null` Identity/get is held to.
    identity_limit: Option<usize>,
    drop_mailbox_get: bool,
    /// Replace the `Identity/get` rows of one account, over `identity_rows`.
    identity_rows_for: HashMap<&'static str, serde_json::Value>,
    /// The raw `createdIds` JSON a request asking for the map is answered
    /// with.
    created_ids_reply: Option<&'static str>,
    /// Refuse, with this SetError, each import carrying more keywords than
    /// the number beside it; its submission then has no Email to send.
    import_keyword_limit: Option<(usize, serde_json::Value)>,
    /// Staging Emails a restamped send linked to the draft (`Email/query`).
    stagings: Vec<String>,
    /// Whether a submission names those staging Emails.
    staging_sent: bool,
    staged_send_at: Option<&'static str>,
    /// Live ids and total before a guarded reschedule cancel. After it
    /// the usual query scripts describe any newly arrived rival.
    before_cancel: (Vec<&'static str>, usize),
    /// Another submission moves the EmailSubmission state after this client's
    /// first write to it.
    submitted_since: bool,
    /// The `blobId` an imported Email reads back with, over the uploaded one.
    repaired_blob: Option<&'static str>,
    /// The stored message of an Email, over [`STORED_DRAFT`].
    messages: HashMap<&'static str, &'static [u8]>,
    /// The `receivedAt` of an Email. Without one the answer omits it.
    received: HashMap<&'static str, &'static str>,
    /// The state Email reads answer, over the default.
    created_read_state: Option<&'static str>,
    /// Serve every Email read asking for `messageId` as a verified held
    /// Email (`held_send`) with this Message-ID, in Drafts.
    held_message_id: Option<&'static str>,
    held_markers: Arc<std::sync::Mutex<HashMap<String, std::collections::HashSet<String>>>>,
    /// Serve every keyword read as a filed schedule's Email: in Sent,
    /// without `$draft` (`schedule_claim`).
    filed: bool,
    /// Report `total` on the default `EmailSubmission/query` answer.
    submission_query_total: bool,
    /// Every keyword a landed `Email/set` patch put on or took off, over the
    /// row an Email is otherwise served with.
    patched: Arc<std::sync::Mutex<HashMap<String, std::collections::BTreeMap<String, bool>>>>,
    /// Refuse, `tooManyKeywords`, each write that puts a claim on an Email.
    claims_refused: bool,
    /// Drop the answer of this many `EmailSubmission/query` calls.
    queries_lost: Arc<std::sync::atomic::AtomicUsize>,
    /// Move the Email state with every landed `Email/set`, and answer
    /// `stateMismatch` to one guarded by an older state, as a server does.
    strict_state: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// The submissions a query by Email alone lists, whatever their status.
    original_ids: Vec<&'static str>,
    /// The `undoStatus` the default scheduled row reads back as, read by
    /// read, and `pending` once they run out.
    row_statuses: Arc<std::sync::Mutex<std::collections::VecDeque<&'static str>>>,
    claim_reply: &'static str,
    /// The `undoStatus` of every submission naming a held Email. `"queued"`
    /// is one the server stored as final and still has in its queue: queries
    /// call it final and its row reads pending.
    held_statuses: Vec<&'static str>,
    /// Another client submits the held Email once its rows were read.
    submitted_behind: bool,
    /// The Email the last submission query was about.
    asked_email: Arc<std::sync::Mutex<serde_json::Value>>,
    /// Read every row of a held Email with an unknown `undoStatus`.
    unreadable_rows: bool,
    /// Guarded Email updates (a held restore) answered `stateMismatch`
    /// before one lands: unrelated mail moving the account's Email state.
    restore_mismatches: Arc<std::sync::atomic::AtomicUsize>,
    /// Keywords a held Email carries beside its hold.
    held_links: Vec<String>,
    /// Replace the `Mailbox/get` rows.
    mailbox_rows: Option<serde_json::Value>,
    /// The `mailboxIds` of an Email, over the default of Drafts alone.
    placements: HashMap<&'static str, serde_json::Value>,
    /// The `keywords` of an Email, over `draft_keywords` and a hold.
    keyword_rows: HashMap<&'static str, serde_json::Value>,
    /// The Emails whose guarded `Email/set` is refused, `forbidden` unless
    /// `write_refusal` says otherwise.
    write_refused: Vec<&'static str>,
    write_refusal: &'static str,
    /// Refuse `Email/query` with this method error.
    email_query_error: Option<&'static str>,
    /// Drop the answer of this many Email destroys that landed.
    destroys_lost: Arc<std::sync::atomic::AtomicUsize>,
    /// The `undoStatus` a submission this double accepted reads back as, or
    /// `"unstored"`: the server keeps no record of it.
    accepted_status: &'static str,
    /// Emails a destroy with a dropped answer removed.
    destroyed: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}

/// The server-side submission the race double serves: its `undoStatus`
/// and EmailSubmission state, and what a concurrent writer leaves behind.
struct SubmissionRace {
    status: &'static str,
    state: &'static str,
    /// The status the concurrent writer leaves (`canceled` when another
    /// reschedule won, `pending` for unrelated submission traffic). Applied
    /// once, as the first guarded cancel arrives.
    concurrent: Option<&'static str>,
}

impl SendTransport {
    fn new(
        fail_submission: bool,
        fail_cancel: bool,
        fail_probe_after_submission: bool,
        missing_email: bool,
    ) -> Self {
        Self {
            requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            submission_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            submission_reply: None,
            cleanup_reply: None,
            cleanup_mismatches: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cleanup_touched: None,
            cleanup_rival: false,
            cleanup_paged: false,
            submission_query_limit: None,
            fail_submission,
            fail_cancel,
            omit_cancel: false,
            cancel_error: "cannotUnsend",
            submission_echo: None,
            submission_query_ids: Vec::new(),
            create_mismatches: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            mismatch_is_rival_send: false,
            rival_sent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_probe_after_submission,
            missing_email,
            draft_keywords: Some(serde_json::json!({"$DrAfT": true})),
            draft_from_fields: vec![" identity@example.test"],
            implicit_email_state: None,
            implicit_answer: "applied",
            implicit_old_state: None,
            create_http_status: None,
            submission_get: None,
            race: None,
            uploads: Arc::new(std::sync::Mutex::new(Vec::new())),
            identity_rows: None,
            identity_limit: None,
            drop_mailbox_get: false,
            identity_rows_for: HashMap::new(),
            created_ids_reply: None,
            import_keyword_limit: None,
            stagings: Vec::new(),
            staging_sent: false,
            staged_send_at: None,
            before_cancel: (vec!["old-submission"], 1),
            submitted_since: false,
            repaired_blob: None,
            messages: HashMap::new(),
            received: HashMap::new(),
            created_read_state: None,
            held_message_id: None,
            held_markers: Arc::default(),
            filed: false,
            submission_query_total: false,
            patched: Arc::default(),
            claims_refused: false,
            queries_lost: Arc::default(),
            strict_state: None,
            original_ids: Vec::new(),
            row_statuses: Arc::default(),
            claim_reply: "applied",
            held_statuses: Vec::new(),
            submitted_behind: false,
            asked_email: Arc::default(),
            unreadable_rows: false,
            restore_mismatches: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            held_links: Vec::new(),
            mailbox_rows: None,
            placements: HashMap::new(),
            keyword_rows: HashMap::new(),
            write_refused: Vec::new(),
            write_refusal: "forbidden",
            email_query_error: None,
            destroys_lost: Arc::default(),
            accepted_status: "final",
            destroyed: Arc::default(),
        }
    }

    /// Whether a lookup by the links of a draft finds the Email `id`. One whose
    /// row states no link is taken to have the draft's.
    fn linked_as_asked(&self, id: &str, filter: &serde_json::Value) -> bool {
        let Some(asked) = filter["conditions"].as_array() else {
            return true;
        };
        assert_eq!(filter["operator"], "OR");
        let own = self.links_in_row(id);
        own.is_empty()
            || asked
                .iter()
                .any(|link| own.iter().any(|own| link["hasKeyword"] == own.as_str()))
    }

    fn links_in_row(&self, id: &str) -> Vec<String> {
        self.keyword_rows
            .get(id)
            .and_then(|row| row.as_object())
            .into_iter()
            .flat_map(|row| row.keys())
            .filter(|keyword| keyword.starts_with("$bifrost-sent-for-"))
            .cloned()
            .collect()
    }

    /// The row of the Email this double created or imported, as written.
    fn created_email(&self) -> Option<serde_json::Value> {
        let creates = self
            .calls("Email/import")
            .into_iter()
            .map(|call| call["emails"].clone())
            .chain(
                self.calls("Email/set")
                    .into_iter()
                    .map(|call| call["create"].clone()),
            );
        creates
            .filter_map(|create| create.as_object()?.values().next().cloned())
            .next_back()
    }

    /// The `Email/set` writes to one Email, in order: its patch, or
    /// `"destroy"`.
    fn writes_to(&self, id: &str) -> Vec<serde_json::Value> {
        self.calls("Email/set")
            .into_iter()
            .filter_map(|call| {
                if call["destroy"] == serde_json::json!([id]) {
                    Some(serde_json::json!("destroy"))
                } else {
                    call["update"].get(id).cloned()
                }
            })
            .collect()
    }

    fn uploads(&self) -> Vec<Vec<u8>> {
        self.uploads.lock().expect("recorded uploads").clone()
    }

    fn calls(&self, method: &str) -> Vec<serde_json::Value> {
        self.requests
            .lock()
            .expect("recorded requests")
            .iter()
            .flat_map(|request| request.iter())
            .filter(|call| call[0] == serde_json::json!(method))
            .map(|call| call[1].clone())
            .collect()
    }

    fn method_sequence(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("recorded requests")
            .iter()
            .flat_map(|request| request.iter())
            .map(|call| call[0].as_str().expect("method name").to_string())
            .collect()
    }

    fn apply_held_markers(&self, id: &str, patch: &serde_json::Map<String, serde_json::Value>) {
        let mut all = self.held_markers.lock().unwrap();
        let markers = all.entry(id.to_owned()).or_default();
        let mut patched = self.patched.lock().unwrap();
        let patched = patched.entry(id.to_owned()).or_default();
        for (path, value) in patch {
            let Some(keyword) = path.strip_prefix("keywords/") else {
                continue;
            };
            patched.insert(keyword.to_owned(), value == true);
            if keyword.starts_with("$bifrost-withdrawn-")
                || keyword.starts_with("$bifrost-dispatching-")
                || keyword.starts_with("$bifrost-withdrawing-")
                || keyword.starts_with("$bifrost-cancelling-")
                || keyword == "$bifrost-rescheduling"
            {
                if value == true {
                    markers.insert(keyword.to_owned());
                } else {
                    markers.remove(keyword);
                }
            }
        }
    }

    fn strict_email_state(&self) -> Option<String> {
        let state = self.strict_state.as_ref()?;
        Some(format!(
            "email-state-{}",
            state.load(std::sync::atomic::Ordering::Relaxed)
        ))
    }

    fn keyed(key: &str, value: serde_json::Value) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert(key.to_string(), value);
        serde_json::Value::Object(object)
    }
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for SendTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value =
            serde_json::from_slice(&body).expect("the client emits JSON");
        let calls = request["methodCalls"]
            .as_array()
            .expect("method calls array")
            .clone();
        self.requests
            .lock()
            .expect("recorded requests")
            .push(calls.clone());

        let refused_import = self.import_keyword_limit.as_ref().filter(|(limit, _)| {
            calls.iter().any(|call| {
                call[0] == "Email/import"
                    && call[1]["emails"]["i0"]["keywords"]
                        .as_object()
                        .is_some_and(|keywords| keywords.len() > *limit)
            })
        });
        let mut responses = Vec::with_capacity(calls.len());
        for call in calls {
            let method = call[0].as_str().expect("method name");
            let args = &call[1];
            let call_id = call[2].as_str().expect("call id").to_string();
            if method == "EmailSubmission/query"
                && args["limit"] == 2
                && args["filter"]["conditions"][1]["operator"] == "OR"
                && self
                    .calls("EmailSubmission/get")
                    .last()
                    .is_some_and(|get| get["ids"][0] == "old-submission")
            {
                assert_eq!(args["filter"]["conditions"][0]["emailIds"][0], "email-old");
                assert_eq!(args["calculateTotal"], true);
                responses.push(serde_json::json!([method, {
                    "accountId": args["accountId"], "queryState": "before-cancel",
                    "canCalculateChanges": false, "position": 0,
                    "ids": self.before_cancel.0, "total": self.before_cancel.1,
                }, call_id]));
                continue;
            }
            if method == "EmailSubmission/query"
                && self
                    .queries_lost
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |left| left.checked_sub(1),
                    )
                    .is_ok()
            {
                return Err(crate::test_wire::Refused::lost("scripted query drop"));
            }
            if method == "Mailbox/get" && self.drop_mailbox_get {
                return Err(crate::test_wire::Refused::lost("scripted role lookup drop"));
            }
            if method == "EmailSubmission/set" {
                self.submission_seen
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(code) = self.create_http_status
                    && args["create"].is_object()
                {
                    return Err(crate::test_wire::Refused::answered(code, ""));
                }
            }
            if method == "Email/get"
                && args["ids"].as_array().is_some_and(Vec::is_empty)
                && self.fail_probe_after_submission
                && self
                    .submission_seen
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(crate::test_wire::Refused::new(
                    "scripted post-submission probe failure",
                ));
            }

            let account_id = args["accountId"].clone();
            if method == "Email/query"
                && let Some(error) = self.email_query_error
            {
                responses.push(serde_json::json!(["error", {"type": error}, call_id]));
                continue;
            }
            if method == "Email/set"
                && let Some(state) = self.strict_email_state()
                && args["ifInState"].as_str().is_some_and(|at| at != state)
            {
                responses.push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                continue;
            }
            if method == "EmailSubmission/set"
                && args["create"].is_object()
                && !args["ifInState"].is_null()
                && self
                    .create_mismatches
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |left| left.checked_sub(1),
                    )
                    .is_ok()
            {
                if self.mismatch_is_rival_send {
                    self.rival_sent
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                responses.push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                continue;
            }
            if method == "Email/set"
                && args["destroy"].is_array()
                && !args["ifInState"].is_null()
                && self
                    .cleanup_mismatches
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |left| left.checked_sub(1),
                    )
                    .is_ok()
            {
                if self.cleanup_rival {
                    self.rival_sent
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                responses.push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                continue;
            }
            if method == "Email/set"
                && args["update"]["email-old"]["keywords/$draft"] == true
                && !args["ifInState"].is_null()
                && self
                    .restore_mismatches
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |left| left.checked_sub(1),
                    )
                    .is_ok()
            {
                if self.cleanup_rival {
                    self.rival_sent
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                responses.push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                continue;
            }
            if method == "Email/set" && !args["ifInState"].is_null() {
                let target = args["destroy"][0].as_str().or_else(|| {
                    args["update"]
                        .as_object()
                        .and_then(|update| update.keys().next())
                        .map(String::as_str)
                });
                if let Some(target) = target.filter(|id| self.write_refused.contains(id)) {
                    let lane = if args["destroy"].is_array() {
                        "notDestroyed"
                    } else {
                        "notUpdated"
                    };
                    let mut result = serde_json::json!({
                        "accountId": account_id,
                        "oldState": args["ifInState"],
                        "newState": args["ifInState"],
                    });
                    result[lane] =
                        Self::keyed(target, serde_json::json!({"type": self.write_refusal}));
                    responses.push(serde_json::json!(["Email/set", result, call_id]));
                    continue;
                }
                if self.claims_refused
                    && let Some((id, patch)) = args["update"]
                        .as_object()
                        .and_then(|update| update.iter().next())
                    && patch.as_object().unwrap().iter().any(|(path, value)| {
                        path.strip_prefix("keywords/").is_some_and(|keyword| {
                            bifrost_types::compose::draft_markers::is_operation_marker(keyword)
                        }) && value == true
                    })
                {
                    let mut result = serde_json::json!({
                        "accountId": account_id,
                        "oldState": args["ifInState"],
                        "newState": args["ifInState"],
                    });
                    result["notUpdated"] =
                        Self::keyed(id, serde_json::json!({"type": "tooManyKeywords"}));
                    responses.push(serde_json::json!(["Email/set", result, call_id]));
                    continue;
                }
                if args["destroy"].is_array()
                    && self
                        .destroys_lost
                        .try_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |left| left.checked_sub(1),
                        )
                        .is_ok()
                {
                    self.destroyed
                        .lock()
                        .unwrap()
                        .push(args["destroy"][0].clone());
                    return Err(crate::test_wire::Refused::lost("destroy answer lost"));
                }
            }
            if method == "Email/changes" {
                let first_page = self.cleanup_paged
                    && matches!(
                        args["sinceState"].as_str(),
                        Some("email-created-state" | "email-imported-state")
                    );
                let mut result = serde_json::json!({
                    "accountId": account_id,
                    "oldState": args["sinceState"],
                    "newState": if first_page { "email-page-state" } else { "email-changed-state" },
                    "hasMoreChanges": first_page,
                    "created": [],
                    "updated": ["unrelated-email"],
                    "destroyed": []
                });
                if let Some(list) = self.cleanup_touched
                    && !first_page
                {
                    result[list] = serde_json::json!(["email-created"]);
                }
                responses.push(serde_json::json!(["Email/changes", result, call_id]));
                continue;
            }
            if let Some(race) = &self.race
                && method == "EmailSubmission/set"
                && args["update"].is_object()
            {
                let mut race = race.lock().expect("race state");
                if let Some(status) = race.concurrent.take() {
                    race.status = status;
                    race.state = "submission-state-moved";
                }
                // Unguarded, the lenient server this double models accepts a
                // second `canceled` patch as an already-satisfied update.
                if !args["ifInState"].is_null()
                    && args["ifInState"] != serde_json::json!(race.state)
                {
                    responses
                        .push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                    continue;
                }
                race.status = "canceled";
                race.state = "submission-state-canceled";
            }
            // RFC 8620 section 5.1: an `ids: null` get returns every record
            // only while their count is within `maxObjectsInGet`; a by-id
            // read is held to the same limit by the ids it names.
            if method == "Identity/get"
                && let Some(limit) = self.identity_limit
            {
                let count = match args["ids"].as_array() {
                    Some(ids) => ids.len(),
                    None => self
                        .identity_rows
                        .as_ref()
                        .map_or(2, |rows| rows.as_array().expect("identity rows").len()),
                };
                if count > limit {
                    responses
                        .push(serde_json::json!(["error", {"type": "requestTooLarge"}, call_id]));
                    continue;
                }
            }
            let result = match method {
                "Email/import" if self.submission_reply == Some("import_mismatch") => {
                    responses
                        .push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                    continue;
                }
                "Email/import" if self.submission_reply == Some("refused_email") => {
                    serde_json::json!({
                        "accountId": account_id,
                        "oldState": "email-state",
                        "newState": "email-state",
                        "notCreated": {"i0": {"type": "forbidden"}}
                    })
                }
                "Email/import" if refused_import.is_some() => serde_json::json!({
                    "accountId": account_id,
                    "oldState": "email-state",
                    "newState": "email-state",
                    "notCreated": {"i0": refused_import.unwrap().1}
                }),
                "EmailSubmission/set" if refused_import.is_some() => serde_json::json!({
                    "accountId": account_id,
                    "oldState": "submission-state",
                    "newState": "submission-state",
                    "notCreated": {"submit0": {
                        "type": "invalidProperties", "properties": ["emailId"]
                    }}
                }),
                "EmailSubmission/get" if self.race.is_some() => {
                    let race = self.race.as_ref().unwrap().lock().expect("race state");
                    serde_json::json!({
                        "accountId": account_id,
                        "state": race.state,
                        "list": [{
                            "id": "old-submission",
                            "identityId": "identity-old",
                            "emailId": "email-old",
                            "undoStatus": race.status,
                            "envelope": {
                                "mailFrom": {"email": "from@example.test", "parameters": null},
                                "rcptTo": [{"email": "to@example.test", "parameters": null}]
                            }
                        }],
                        "notFound": []
                    })
                }
                "Mailbox/get" => serde_json::json!({
                    "accountId": account_id,
                    "state": "mailbox-state",
                    "list": self.mailbox_rows.clone().unwrap_or_else(|| serde_json::json!([
                        {"id": "drafts", "name": "Drafts", "role": "drafts"},
                        {"id": "sent", "name": "Sent", "role": "sent"}
                    ])),
                    "notFound": []
                }),
                "Email/query" => {
                    let position = args["position"]
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or(0);
                    let ids: Vec<_> = self
                        .stagings
                        .iter()
                        .filter(|id| self.linked_as_asked(id, &args["filter"]))
                        .skip(position)
                        .take(
                            args["limit"]
                                .as_u64()
                                .and_then(|value| usize::try_from(value).ok())
                                .unwrap_or(256),
                        )
                        .collect();
                    serde_json::json!({
                        "accountId": account_id,
                        "queryState": "email-query",
                        "canCalculateChanges": false,
                        "position": position,
                        "ids": ids,
                        "total": self
                            .stagings
                            .iter()
                            .filter(|id| self.linked_as_asked(id, &args["filter"]))
                            .count()
                    })
                }
                "EmailSubmission/query"
                    if args["filter"]["conditions"][1]["undoStatus"].is_string() =>
                {
                    let status = &args["filter"]["conditions"][1]["undoStatus"];
                    let found = self.held_statuses.iter().any(|held| status == held);
                    serde_json::json!({
                        "accountId": account_id,
                        "queryState": "submission-query",
                        "canCalculateChanges": false,
                        "position": 0,
                        "ids": if found { vec!["held-submission"] } else { Vec::new() }
                    })
                }
                "EmailSubmission/query"
                    if args["filter"]["conditions"][1]["operator"] == "OR"
                        && self
                            .held_statuses
                            .iter()
                            .any(|status| *status != "canceled") =>
                {
                    *self.asked_email.lock().unwrap() =
                        args["filter"]["conditions"][0]["emailIds"][0].clone();
                    let mut ids: Vec<_> = self
                        .held_statuses
                        .iter()
                        .filter(|status| **status != "canceled")
                        .map(|status| format!("held-{status}"))
                        .collect();
                    if self.submitted_behind
                        && self.calls("EmailSubmission/get").iter().any(|get| {
                            get["ids"][0]
                                .as_str()
                                .is_some_and(|id| id.starts_with("held-"))
                        })
                    {
                        ids.push("held-pending".into());
                    }
                    serde_json::json!({
                        "accountId": account_id,
                        "queryState": "submission-query",
                        "canCalculateChanges": false,
                        "position": 0,
                        "total": ids.len(),
                        "ids": ids,
                    })
                }
                "EmailSubmission/get"
                    if args["ids"][0]
                        .as_str()
                        .is_some_and(|id| id.starts_with("held-")) =>
                {
                    let email = self.asked_email.lock().unwrap().clone();
                    let rows: Vec<_> = args["ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|id| {
                            let status = match id.as_str().unwrap() {
                                _ if self.unreadable_rows => "someday",
                                "held-queued" => "pending",
                                id => id.strip_prefix("held-").unwrap(),
                            };
                            serde_json::json!({"id": id, "emailId": email, "undoStatus": status})
                        })
                        .collect();
                    serde_json::json!({
                        "accountId": account_id,
                        "state": "submission-state",
                        "list": rows,
                        "notFound": []
                    })
                }
                "EmailSubmission/query"
                    if args["filter"]["emailIds"].is_array() && !self.original_ids.is_empty() =>
                {
                    serde_json::json!({
                        "accountId": account_id,
                        "queryState": "submission-query",
                        "canCalculateChanges": false,
                        "position": 0,
                        "ids": self.original_ids,
                        "total": self.original_ids.len(),
                    })
                }
                "EmailSubmission/query"
                    if self.stagings.iter().any(|id| {
                        args["filter"]["conditions"][0]["emailIds"][0] == serde_json::json!(id)
                    }) =>
                {
                    *self.asked_email.lock().unwrap() =
                        args["filter"]["conditions"][0]["emailIds"][0].clone();
                    serde_json::json!({
                        "accountId": account_id,
                        "queryState": "submission-query",
                        "canCalculateChanges": false,
                        "position": 0,
                        "ids": if self.staging_sent { vec!["staged-submission"] } else { Vec::new() },
                        "total": usize::from(self.staging_sent),
                    })
                }
                "EmailSubmission/query" => {
                    let mut result = serde_json::json!({
                        "accountId": account_id,
                        "queryState": "submission-query",
                        "canCalculateChanges": false,
                        "position": 0,
                        "ids": if self.rival_sent.load(std::sync::atomic::Ordering::Relaxed) {
                            vec!["rival-submission"]
                        } else {
                            self.submission_query_ids.clone()
                        }
                    });
                    if let Some(limit) = self.submission_query_limit {
                        result["limit"] = serde_json::json!(limit);
                    }
                    if self.submission_query_total {
                        result["total"] =
                            serde_json::json!(result["ids"].as_array().unwrap().len());
                    }
                    result
                }
                "EmailSubmission/get"
                    if matches!(
                        args["ids"][0].as_str(),
                        Some("new-submission" | "staged-submission")
                    ) =>
                {
                    let unstored = self.accepted_status == "unstored";
                    let row = serde_json::json!({
                        "id": args["ids"][0],
                        "emailId": *self.asked_email.lock().unwrap(),
                        "undoStatus": self.accepted_status,
                        "sendAt": self.staged_send_at,
                    });
                    serde_json::json!({
                        "accountId": account_id,
                        "state": "submission-state-after",
                        "list": if unstored { vec![] } else { vec![row] },
                        "notFound": if unstored { args["ids"].clone() } else { serde_json::json!([]) },
                    })
                }
                "EmailSubmission/get" => {
                    let status = self
                        .row_statuses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or("pending");
                    let (list, not_found) = self.submission_get.clone().unwrap_or_else(|| {
                        (
                            serde_json::json!([{
                                "id": "old-submission",
                                "identityId": "identity-old",
                                "emailId": "email-old",
                                "undoStatus": status,
                                "envelope": {
                                    "mailFrom": {"email": "from@example.test", "parameters": null},
                                    "rcptTo": [{"email": "to@example.test", "parameters": null}]
                                }
                            }]),
                            serde_json::json!([]),
                        )
                    });
                    serde_json::json!({
                        "accountId": account_id,
                        "state": if !self
                            .submission_seen
                            .load(std::sync::atomic::Ordering::Relaxed)
                        {
                            "submission-state"
                        } else if self.submitted_since {
                            "submission-state-moved"
                        } else {
                            "submission-state-after"
                        },
                        "list": list,
                        "notFound": not_found
                    })
                }
                "Email/get" => {
                    let ids = args["ids"].as_array().expect("get ids");
                    if ids.is_empty() {
                        serde_json::json!({
                            "accountId": account_id,
                            "state": "email-probe-state",
                            "list": [],
                            "notFound": []
                        })
                    } else if self.missing_email || self.destroyed.lock().unwrap().contains(&ids[0])
                    {
                        serde_json::json!({
                            "accountId": account_id,
                            "state": "email-state",
                            "list": [],
                            "notFound": ids
                        })
                    } else {
                        let gone = self.destroyed.lock().unwrap().clone();
                        let list = ids
                            .iter()
                            .filter(|id| !gone.contains(id))
                            .map(|id| {
                                let mut email = serde_json::json!({"id": id});
                                if args["properties"]
                                    .as_array()
                                    .is_some_and(|names| names.iter().any(|name| name == "from"))
                                {
                                    email["from"] =
                                        serde_json::json!([{"email": "identity@example.test"}]);
                                    email["to"] =
                                        serde_json::json!([{"email": "rcpt@example.test"}]);
                                }
                                if args["properties"].as_array().is_some_and(|names| {
                                    names.iter().any(|name| name == "header:From:all")
                                }) {
                                    email["header:From:all"] =
                                        serde_json::json!(self.draft_from_fields);
                                }
                                if args["properties"]
                                    .as_array()
                                    .is_some_and(|names| names.iter().any(|name| name == "blobId"))
                                {
                                    email["blobId"] = serde_json::json!("draft-blob");
                                }
                                let wants = |property: &str| {
                                    args["properties"].as_array().is_some_and(|names| {
                                        names.iter().any(|name| name == property)
                                    })
                                };
                                if wants("mailboxIds") && !wants("messageId") {
                                    email["mailboxIds"] = serde_json::json!({"drafts": true});
                                }
                                let wants_keywords =
                                    args["properties"].as_array().is_some_and(|names| {
                                        names.iter().any(|name| name == "keywords")
                                    });
                                if let Some(keywords) = &self.draft_keywords
                                    && wants_keywords
                                {
                                    email["keywords"] = keywords.clone();
                                }
                                // A filed schedule's Email: in Sent, no
                                // `$draft`, carrying whatever reschedule
                                // markers the double has applied.
                                if self.filed && wants_keywords {
                                    email["keywords"] = serde_json::json!({"$seen": true});
                                    email["mailboxIds"] = serde_json::json!({"sent": true});
                                }
                                if wants_keywords
                                    && self.held_message_id.is_none()
                                    && let Some(markers) =
                                        self.held_markers.lock().unwrap().get(id.as_str().unwrap())
                                {
                                    for marker in markers {
                                        email["keywords"][marker] = serde_json::json!(true);
                                    }
                                }
                                if let Some(message_id) = self.held_message_id
                                    && args["properties"].as_array().is_some_and(|names| {
                                        names.iter().any(|name| name == "messageId")
                                    })
                                {
                                    let [hold, digest] = super::held_send::hold_keywords(
                                        message_id,
                                        &crate::mailbox::MailboxId::new("drafts"),
                                    );
                                    email["keywords"] = serde_json::json!({
                                        hold.as_str(): true, digest.as_str(): true
                                    });
                                    for link in &self.held_links {
                                        email["keywords"][link.as_str()] = serde_json::json!(true);
                                    }
                                    email["mailboxIds"] = serde_json::json!({"drafts": true});
                                    email["messageId"] = serde_json::json!([message_id]);
                                    if let Some(markers) =
                                        self.held_markers.lock().unwrap().get(id.as_str().unwrap())
                                    {
                                        for marker in markers {
                                            email["keywords"][marker] = serde_json::json!(true);
                                        }
                                    }
                                }
                                let id = id.as_str().unwrap();
                                if id == "email-created"
                                    && let Some(row) = self.created_email()
                                {
                                    for name in ["keywords", "mailboxIds", "blobId", "messageId"] {
                                        if wants(name) && !row[name].is_null() {
                                            email[name] = row[name].clone();
                                        }
                                    }
                                    // An import has the one of its bytes.
                                    if wants("messageId")
                                        && row["messageId"].is_null()
                                        && let Some(raw) = self.uploads().last()
                                        && let Some(id) = String::from_utf8_lossy(raw)
                                            .lines()
                                            .find_map(|line| line.strip_prefix("Message-ID: <"))
                                            .and_then(|rest| rest.strip_suffix('>'))
                                    {
                                        email["messageId"] = serde_json::json!([id]);
                                    }
                                }
                                if self.messages.contains_key(id) && wants("blobId") {
                                    email["blobId"] = serde_json::json!(format!("raw-{id}"));
                                }
                                if let Some(at) = self.received.get(id)
                                    && wants("receivedAt")
                                {
                                    email["receivedAt"] = serde_json::json!(at);
                                }
                                if let Some(blob) = self.repaired_blob
                                    && wants("blobId")
                                {
                                    email["blobId"] = serde_json::json!(blob);
                                }
                                if let Some(row) = self.placements.get(id)
                                    && wants("mailboxIds")
                                {
                                    email["mailboxIds"] = row.clone();
                                }
                                if let Some(row) = self.keyword_rows.get(id)
                                    && wants_keywords
                                {
                                    email["keywords"] = row.clone();
                                }
                                // Linked to the draft, or no lookup by its
                                // keyword would have found it.
                                if wants_keywords
                                    && id != "email-old"
                                    && self.stagings.iter().any(|staging| staging == id)
                                    && self.links_in_row(id).is_empty()
                                {
                                    email["keywords"][link_to("email-old")] =
                                        serde_json::json!(true);
                                }
                                if wants_keywords
                                    && let Some(patched) = self.patched.lock().unwrap().get(id)
                                    && let Some(keywords) = email["keywords"].as_object_mut()
                                {
                                    for (keyword, on) in patched {
                                        keywords
                                            .retain(|name, _| !name.eq_ignore_ascii_case(keyword));
                                        if *on {
                                            keywords.insert(keyword.clone(), true.into());
                                        }
                                    }
                                }
                                email
                            })
                            .collect::<Vec<_>>();
                        serde_json::json!({
                            "accountId": account_id,
                            "state": self.created_read_state.unwrap_or("email-state"),
                            "list": list,
                            "notFound": ids
                                .iter()
                                .filter(|id| gone.contains(id))
                                .collect::<Vec<_>>()
                        })
                    }
                }
                "Email/set" => {
                    if let Some(destroyed) = args["destroy"].as_array() {
                        if self.cleanup_rival && destroyed[0] == "source-draft" {
                            self.rival_sent
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if self.cleanup_reply == Some("drop") {
                            return Err(crate::test_wire::Refused::lost("cleanup drop"));
                        }
                        if self.cleanup_reply == Some("missing") {
                            serde_json::json!({"accountId":account_id,"oldState":"before","newState":"after"})
                        } else if self.cleanup_reply == Some("notfound") {
                            serde_json::json!({"accountId":account_id,"oldState":args["ifInState"],"newState":args["ifInState"],"notDestroyed":{"email-created":{"type":"notFound"}}})
                        } else if self.cleanup_reply == Some("refused") {
                            serde_json::json!({"accountId":account_id,"oldState":"before","newState":"after","notDestroyed":{"email-created":{"type":"forbidden"}}})
                        } else {
                            if self.strict_state.is_some() {
                                self.destroyed.lock().unwrap().push(destroyed[0].clone());
                            }
                            serde_json::json!({
                                "accountId": account_id,
                                // A real server always reports the state the
                                // set started from. An unconditional destroy
                                // follows the create or import that produced
                                // the Email, so it starts from that state.
                                "oldState": if !args["ifInState"].is_null() {
                                    args["ifInState"].clone()
                                } else if !self.calls("Email/import").is_empty() {
                                    serde_json::json!("email-imported-state")
                                } else {
                                    serde_json::json!("email-created-state")
                                },
                                "newState": "email-deleted-state",
                                "destroyed": destroyed
                            })
                        }
                    } else if let Some(updated) = args["update"].as_object() {
                        for (id, patch) in updated {
                            let patch = patch.as_object().unwrap();
                            let claiming = patch.iter().any(|(path, value)| {
                                path.starts_with("keywords/$bifrost-dispatching-") && value == true
                            });
                            if claiming && self.claim_reply == "lost-unapplied" {
                                return Err(crate::test_wire::Refused::lost("claim lost"));
                            }
                            if claiming && self.claim_reply == "lost-race" {
                                self.held_markers.lock().unwrap().remove(id);
                                self.patched.lock().unwrap().remove(id);
                                responses.push(serde_json::json!(["error", {"type": "stateMismatch"}, call_id]));
                                break;
                            }
                            self.apply_held_markers(id, patch);
                            if claiming && self.claim_reply == "lost-answer" {
                                return Err(crate::test_wire::Refused::lost("claim answer lost"));
                            }
                        }
                        if responses.last().is_some_and(|response| {
                            response[0] == "error" && response[2] == call_id
                        }) {
                            continue;
                        }
                        let updated = updated
                            .keys()
                            .map(|id| (id.clone(), serde_json::Value::Null))
                            .collect::<serde_json::Map<_, _>>();
                        serde_json::json!({
                            "accountId": account_id,
                            "oldState": args["ifInState"],
                            "newState": "email-updated-state",
                            "updated": updated
                        })
                    } else {
                        let create_id = args["create"]
                            .as_object()
                            .expect("email create map")
                            .keys()
                            .next()
                            .expect("email create id");
                        if self.submission_reply == Some("omitted_email") {
                            serde_json::json!({
                                "accountId": account_id,
                                "oldState": "email-state-before-create",
                                "newState": "email-created-state"
                            })
                        } else if self.submission_reply == Some("refused_email") {
                            serde_json::json!({
                                "accountId": account_id,
                                "oldState": "email-state-before-create",
                                "newState": "email-state-before-create",
                                "notCreated": Self::keyed(
                                    create_id,
                                    serde_json::json!({"type": "invalidProperties"})
                                )
                            })
                        } else {
                            serde_json::json!({
                                "accountId": account_id,
                                "oldState": "email-state-before-create",
                                "newState": "email-created-state",
                                "created": Self::keyed(
                                    create_id,
                                    if matches!(
                                        self.submission_reply,
                                        Some("missing_email_id" | "missing_both_ids")
                                    ) {
                                        serde_json::json!({})
                                    } else {
                                        serde_json::json!({"id": "email-created"})
                                    }
                                )
                            })
                        }
                    }
                }
                "Identity/get" => {
                    // Two identities: the user's own and a selectable alias.
                    // A by-id read answers only the row it names.
                    let rows = [
                        ("identity-primary", "identity@example.test"),
                        ("identity-selected", "selected@example.test"),
                    ];
                    let wanted = args["ids"][0].as_str();
                    let rows_here = account_id
                        .as_str()
                        .and_then(|id| self.identity_rows_for.get(id))
                        .or(self.identity_rows.as_ref());
                    let list = match rows_here {
                        Some(rows) => rows
                            .as_array()
                            .expect("identity rows")
                            .iter()
                            .filter(|row| {
                                wanted.is_none_or(|wanted| row["id"].as_str() == Some(wanted))
                            })
                            .cloned()
                            .collect::<Vec<_>>(),
                        None => rows
                            .iter()
                            .filter(|(id, _)| wanted.is_none_or(|wanted| wanted == *id))
                            .map(|(id, email)| {
                                serde_json::json!({"id": id, "name": "Sender", "email": email})
                            })
                            .collect::<Vec<_>>(),
                    };
                    serde_json::json!({
                        "accountId": account_id,
                        "state": "identity-state",
                        "list": list,
                        "notFound": []
                    })
                }
                "Email/import" if self.submission_reply == Some("omitted_email") => {
                    serde_json::json!({
                        "accountId": account_id,
                        "oldState": "email-state-before-import",
                        "newState": "email-imported-state"
                    })
                }
                "Email/import" => serde_json::json!({
                    "accountId": account_id,
                    "oldState": "email-state-before-import",
                    "newState": "email-imported-state",
                    "created": {
                        "i0": if matches!(
                            self.submission_reply,
                            Some("missing_email_id" | "missing_both_ids")
                        ) {
                            serde_json::json!({})
                        } else {
                            serde_json::json!({"id": "email-created"})
                        }
                    }
                }),
                "Blob/copy" => {
                    let source = args["blobIds"].as_array().expect("blob ids");
                    let copied = source
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(|id| (id.to_string(), serde_json::json!(format!("copy-{id}"))))
                        .collect::<serde_json::Map<_, _>>();
                    serde_json::json!({
                        "fromAccountId": args["fromAccountId"],
                        "accountId": account_id,
                        "copied": copied,
                        "notCopied": {}
                    })
                }
                "EmailSubmission/set" => {
                    let mut result = serde_json::json!({
                        "accountId": account_id,
                        "oldState": "submission-state",
                        "newState": "submission-state-after"
                    });
                    if let Some(update) = args["update"].as_object()
                        && !self.omit_cancel
                    {
                        let id = update.keys().next().expect("submission update id");
                        if self.fail_cancel {
                            result["notUpdated"] = Self::keyed(
                                id,
                                serde_json::json!({
                                    "type": self.cancel_error,
                                    "description": "already released"
                                }),
                            );
                        } else {
                            result["updated"] = Self::keyed(id, serde_json::Value::Null);
                        }
                    }
                    if let Some(create) = args["create"].as_object() {
                        let id = create.keys().next().expect("submission create id");
                        if self.fail_submission {
                            result["notCreated"] = Self::keyed(
                                id,
                                serde_json::json!({
                                    "type": "invalidRecipients",
                                    "description": "recipient refused"
                                }),
                            );
                        } else {
                            let mut created = if matches!(
                                self.submission_reply,
                                Some("missing_submission_id" | "missing_both_ids")
                            ) {
                                serde_json::json!({})
                            } else {
                                serde_json::json!({"id": "new-submission"})
                            };
                            if let Some(echo) = self.submission_echo {
                                created["emailId"] = serde_json::json!(echo);
                            }
                            result["created"] = Self::keyed(id, created);
                        }
                    }
                    result
                }
                other => panic!("unexpected method {other}"),
            };
            if method == "EmailSubmission/set" && args["create"].is_object() {
                match self.submission_reply {
                    Some("envelope") => return Ok(Bytes::from_static(b"invalid envelope")),
                    Some("partial") => {
                        responses.push(
                            serde_json::json!(["error", {"type":"serverPartialFail"}, call_id]),
                        );
                        continue;
                    }
                    Some("transport") => {
                        // Dropped after the request was handed to the wire:
                        // whether the server applied it is unknown.
                        return Err(crate::test_wire::Refused::lost(
                            "scripted replacement transport failure",
                        ));
                    }
                    Some("refused-connection") => {
                        return Err(crate::test_wire::Refused::new("connection refused"));
                    }
                    Some("missing") => continue,
                    Some("decode") => {
                        responses.push(serde_json::json!([method, {"created": false}, call_id]));
                        continue;
                    }
                    Some("empty") => {
                        responses.push(serde_json::json!([method, {
                                "accountId": account_id,
                                "newState": "submission-state-after"
                            }, call_id]));
                        continue;
                    }
                    Some("method") => {
                        responses
                            .push(serde_json::json!(["error", {"type": "forbidden"}, call_id]));
                        continue;
                    }
                    _ => {}
                }
            }
            let mut result = result;
            if let Some(state) = &self.strict_state {
                if method == "Email/set" {
                    result["oldState"] = serde_json::json!(self.strict_email_state());
                    state.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    result["newState"] = serde_json::json!(self.strict_email_state());
                } else if method == "Email/get" {
                    result["state"] = serde_json::json!(self.strict_email_state());
                }
            }
            responses.push(serde_json::json!([method, result, call_id.clone()]));
            let email_success_update = args["onSuccessUpdateEmail"].is_object();
            let email_success_destroy = args["onSuccessDestroyEmail"].is_array();
            if method == "EmailSubmission/set"
                && self.implicit_email_state.is_some()
                && !self.fail_submission
                && !(self.fail_cancel && args["update"].is_object())
                && (email_success_update || email_success_destroy)
            {
                // The implicit Email/set answers for the submitted
                // Email's real id: the draft's for `draft_send`, the
                // created/imported Email's otherwise.
                let email_id = args["create"]
                    .as_object()
                    .and_then(|create| create.values().next())
                    .and_then(|submission| submission["emailId"].as_str())
                    // A `#<creation-id>` reference resolves to the Email
                    // this request created or imported.
                    .filter(|id| !id.starts_with('#'))
                    // An update (a held cancel's restore) patches the Email
                    // the updated submission names.
                    .or_else(|| args["update"].is_object().then_some("email-old"))
                    .unwrap_or("email-created")
                    .to_string();
                let mut implicit = serde_json::json!({
                    "accountId": account_id.clone(),
                    "oldState": if responses.iter().any(|r| r[0] == "Email/import") {
                        "email-imported-state"
                    } else {
                        "email-created-state"
                    },
                    "newState": self.implicit_email_state,
                });
                if let Some(state) = self.implicit_old_state {
                    implicit["oldState"] = serde_json::json!(state);
                }
                let refusal = serde_json::json!({"type": "forbidden"});
                match (self.implicit_answer, email_success_update) {
                    ("method", _) => {
                        responses.push(serde_json::json!([
                            "error",
                            {"type": "forbidden"},
                            call_id
                        ]));
                        continue;
                    }
                    ("refused", true) => {
                        implicit["notUpdated"] = Self::keyed(&email_id, refusal);
                    }
                    ("refused", false) => {
                        implicit["notDestroyed"] = Self::keyed(&email_id, refusal);
                    }
                    ("notfound", true) => {
                        implicit["notUpdated"] =
                            Self::keyed(&email_id, serde_json::json!({"type": "notFound"}));
                    }
                    ("notfound", false) => {
                        implicit["notDestroyed"] =
                            Self::keyed(&email_id, serde_json::json!({"type": "notFound"}));
                    }
                    ("unanswered", _) => {}
                    (_, true) => {
                        let patch = args["onSuccessUpdateEmail"].as_object().unwrap();
                        let patch = patch.values().next().unwrap().as_object().unwrap();
                        self.apply_held_markers(&email_id, patch);
                        implicit["updated"] = Self::keyed(&email_id, serde_json::Value::Null);
                    }
                    (_, false) => {
                        implicit["destroyed"] = serde_json::json!([email_id]);
                    }
                }
                responses.push(serde_json::json!(["Email/set", implicit, call_id]));
            }
        }

        let envelope = serde_json::json!({
            "sessionState": "session-1",
            "methodResponses": responses
        })
        .to_string();
        // Spliced in as raw text so a test can send what a JSON value cannot
        // hold, such as a repeated key.
        Ok(bytes::Bytes::from(match self.created_ids_reply {
            Some(created) if !request["createdIds"].is_null() => format!(
                "{},\"createdIds\":{created}}}",
                envelope.strip_suffix('}').expect("an object")
            ),
            _ => envelope,
        }))
    }

    fn upload(
        &self,
        url: &str,
        body: Vec<u8>,
        _content_type: Option<&str>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let size = body.len();
        self.uploads.lock().expect("recorded uploads").push(body);
        Ok(bytes::Bytes::from(
            serde_json::json!({
                "accountId": url.trim_end_matches('/').rsplit('/').next(),
                "blobId": "blob-1",
                "type": "message/rfc822",
                "size": size
            })
            .to_string(),
        ))
    }

    /// The stored draft's message, for a restamped send.
    fn download(&self, url: &str) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let own = self
            .messages
            .iter()
            .find(|(id, _)| url.contains(&format!("raw-{id}")));
        Ok(bytes::Bytes::from_static(
            own.map_or(STORED_DRAFT, |(_, message)| message),
        ))
    }
}

/// The message the send double's draft holds, dated long before it is sent.
const STORED_DRAFT: &[u8] = b"From: identity@example.test\r\nTo: rcpt@example.test\r\nDate: Mon, 1 Jan 2001 00:00:00 +0000\r\nMessage-ID: <draft@example.test>\r\nSubject: s\r\n\r\nbody\r\n";

/// A draft nobody has sent, under an id a sent one had elsewhere.
const ANOTHER_MESSAGE: &[u8] = b"From: identity@example.test\r\nTo: rcpt@example.test\r\nDate: Tue, 2 Jan 2001 00:00:00 +0000\r\nMessage-ID: <other@example.test>\r\nSubject: another\r\n\r\nunsent\r\n";

fn send_account(transport: SendTransport) -> MailAccount {
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    session["capabilities"]["urn:ietf:params:jmap:submission"] = serde_json::json!({});
    session["accounts"]["primary"]["accountCapabilities"]["urn:ietf:params:jmap:submission"] =
        serde_json::json!({"maxDelayedSend": 3600});
    session["primaryAccounts"]["urn:ietf:params:jmap:submission"] = serde_json::json!("primary");
    session["accounts"]["shared"]["accountCapabilities"]["urn:ietf:params:jmap:submission"] =
        serde_json::json!({"maxDelayedSend": 0});
    let client = crate::client::Client::with_transport(
        transport,
        serde_json::from_value(session).expect("submission session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    crate::sync::registry::Slot::new(client, "primary")
}

#[tokio::test]
async fn foreign_send_copies_uploaded_attachment_into_its_account() {
    let transport = SendTransport::new(false, false, false, false);
    let primary = send_account(transport.clone());
    let shared: MailAccount = crate::sync::registry::Slot::new(primary.client().clone(), "shared");
    let handle = bifrost_types::AttachmentHandle(encode_attachment_handle(
        "primary",
        "source-blob",
        Some("image/png"),
    ));

    let attachments = attachment_parts(&shared, Vec::new(), vec![handle], AccountOperation::Send)
        .await
        .expect("cross-account handle is copied before Email/set");

    let copy = transport.calls("Blob/copy");
    assert_eq!(copy.len(), 1);
    assert_eq!(copy[0]["fromAccountId"], "primary");
    assert_eq!(copy[0]["accountId"], "shared");
    assert_eq!(copy[0]["blobIds"], serde_json::json!(["source-blob"]));
    assert_eq!(
        attachments[0]
            .blob_id()
            .map(crate::core::id::BlobId::as_str),
        Some("copy-source-blob")
    );
    assert_eq!(attachments[0].content_type(), Some("image/png"));
}

/// A handle uploaded to an account the session no longer holds (a revoked
/// share) is answered locally, whichever account the draft lands in: no
/// `Blob/copy` reaches the wire, and a same-account handle does not slip
/// through the fast path either.
#[tokio::test]
async fn an_attachment_handle_from_a_departed_account_is_refused_locally() {
    let transport = SendTransport::new(false, false, false, false);
    let primary = send_account(transport.clone());
    let departed: MailAccount =
        crate::sync::registry::Slot::new(primary.client().clone(), "departed");
    for mail in [&primary, &departed] {
        let handle = bifrost_types::AttachmentHandle(encode_attachment_handle(
            "departed",
            "source-blob",
            Some("image/png"),
        ));
        let error = attachment_parts(mail, Vec::new(), vec![handle], AccountOperation::Send)
            .await
            .expect_err("the source account is gone from the session");
        assert!(
            matches!(
                error.kind(),
                bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Account)
            ),
            "{error:?}"
        );
    }
    assert!(transport.calls("Blob/copy").is_empty());
}

#[test]
fn attachment_handles_carry_their_source_account_and_reject_legacy_values() {
    assert_eq!(
        decode_attachment_handle(&encode_attachment_handle(
            "primary",
            "B1",
            Some("image/png")
        )),
        Some((
            "primary".to_string(),
            "B1".to_string(),
            Some("image/png".to_string())
        ))
    );
    assert_eq!(decode_attachment_handle("jmap:B1\nimage/png"), None);
}

fn send_state_map() -> StateMap {
    crate::sync::state_cache::seeded(std::collections::HashMap::new())
}

fn basic_send_request() -> bifrost_types::SendRequest {
    let mut request = bifrost_types::SendRequest::default();
    request.from = Some(bifrost_types::Address::bare("from@example.test"));
    request.to = vec![bifrost_types::Address::bare("to@example.test")];
    request.body_text = Some("hello".to_string());
    request
}

#[tokio::test]
async fn keyword_patch_avoids_an_account_wide_state_probe_and_precondition() {
    let transport = SendTransport::new(false, false, false, false);
    let states = send_state_map();
    state_cache::set(&states, "primary", "cached-state".into()).await;

    set_keyword(
        crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ),
        MutationTarget::Message(ObjectId("email-old".to_string())),
        "$seen".into(),
        true,
    )
    .await
    .expect("commutative keyword patch succeeds");

    assert_eq!(transport.method_sequence(), vec!["Email/set"]);
    let sets = transport.calls("Email/set");
    assert_eq!(sets.len(), 1);
    assert!(sets[0].get("ifInState").is_none());
    assert_eq!(sets[0]["update"]["email-old"]["keywords/$seen"], true);
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("cached-state")
    );
}

#[tokio::test]
async fn send_mailbox_preflight_retries_after_connection_drop() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.drop_mailbox_get = true;
    let submission =
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap();

    let error = send_message(submission, 3600, None, basic_send_request())
        .await
        .expect_err("the mailbox lookup lost its response");

    assert_eq!(error.operation(), Some(AccountOperation::Send));
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Retry(_)),
        "{error:?}"
    );
    assert_eq!(transport.method_sequence(), ["Identity/get", "Mailbox/get"]);
}

#[tokio::test]
async fn send_does_not_bless_unobserved_concurrent_email_changes() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-send");
    let states = send_state_map();
    state_cache::set(&states, "primary", "unobserved-predecessor".into()).await;
    send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport), Arc::clone(&states)))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        None,
        basic_send_request(),
    )
    .await
    .expect("submission succeeds independently of the cached guard");
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("unobserved-predecessor")
    );
}

#[tokio::test]
async fn send_advances_email_state_from_implicit_email_set_response() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-send");
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-state-before-create".into()).await;

    let sent = send_message(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        3600,
        None,
        basic_send_request(),
    )
    .await
    .expect("submission succeeds");

    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["emailId"], "#c0");
    assert_eq!(sent.id, message_ref("email-created"));
    assert!(matches!(
        sent.sent_copy,
        bifrost_types::SentCopy::Filed { id: Some(ref id) } if id.0 == pq("email-created")
    ));
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-after-send")
    );
    assert_eq!(
        transport.method_sequence(),
        vec![
            "Identity/get",
            "Mailbox/get",
            "Email/set",
            "EmailSubmission/set"
        ]
    );
    // The From names no listed identity, so the user's own identity is the
    // association and the author stays for the server to judge.
    assert_eq!(submit["identityId"], "identity-primary");
}

#[tokio::test]
async fn personal_send_without_from_or_identity_sends_as_the_users_own_identity() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = None;
    request.bcc = request.to.clone();
    send_message(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        request,
    )
    .await
    .expect("submission succeeds");
    let email = &transport.calls("Email/set")[0]["create"];
    let email = email.as_object().unwrap().values().next().unwrap();
    assert_eq!(email["from"][0]["email"], "identity@example.test");
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-primary");
    // The explicit envelope names a recipient in To and Bcc once.
    let rcpt_to = submit["envelope"]["rcptTo"].as_array().expect("rcptTo");
    assert_eq!(rcpt_to.len(), 1, "{rcpt_to:?}");
    assert_eq!(rcpt_to[0]["email"], "to@example.test");
}

#[tokio::test]
async fn raw_send_advances_email_state_from_implicit_email_set_response() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-raw-send");
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-state-before-import".into()).await;

    send_raw_message(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        Bytes::from_static(b"raw message"),
        None,
    )
    .await
    .expect("submission succeeds");

    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-after-raw-send")
    );
    assert_eq!(
        transport.method_sequence(),
        vec![
            "Identity/get",
            "Mailbox/get",
            "Email/import",
            "EmailSubmission/set"
        ]
    );
    // RFC 8621 requires identityId on every submission create, the raw
    // lane included; with no parseable From it is the user's own identity.
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-primary");
    assert_eq!(submit["emailId"], "#i0");
}

#[tokio::test]
async fn raw_send_submits_the_identity_covering_the_message_from() {
    let transport = SendTransport::new(false, false, false, false);
    send_raw_message(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        Bytes::from_static(
            b"From: Alias <selected@example.test>\r\nTo: to@example.test\r\n\r\nreceipt",
        ),
        None,
    )
    .await
    .expect("submission succeeds");
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-selected");
    // The bytes are the caller's: no envelope is invented for them.
    assert!(submit.get("envelope").is_none());
}

fn raw_send_slot(transport: &SendTransport) -> SubmissionAccount {
    crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
        .view::<crate::core::capability::Submission>()
        .unwrap()
}

#[tokio::test]
async fn raw_send_uploads_the_callers_octets_verbatim() {
    // A folded, quoted From the identity parser reads, mixed line endings,
    // trailing whitespace and non-UTF-8 body octets: any rewrite after the
    // header parse would change at least one of them.
    let raw: &[u8] = b"From: Alias\r\n <\"selected\"@example.test>\r\nTo: to@example.test\n\
Subject: trailing  \r\n\r\nbody \xff\xfe line  \n\r\nend";
    let transport = SendTransport::new(false, false, false, false);
    send_raw_message(raw_send_slot(&transport), Bytes::from(raw.to_vec()), None)
        .await
        .expect("submission succeeds");
    assert_eq!(transport.uploads(), vec![raw.to_vec()]);
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    // The quoted local part is the selected identity's own mailbox.
    assert_eq!(submit["identityId"], "identity-selected");
    assert!(submit.get("envelope").is_none());
}

#[tokio::test]
async fn raw_send_with_an_uncovered_from_submits_the_identity_covering_its_sender() {
    // The From is a mailbox no identity covers; the single Sender is the
    // selected identity's own, so it picks, and the bytes stay the caller's.
    let raw: &[u8] = b"From: Boss <boss@elsewhere.test>\r\nSender: selected@example.test\r\n\
To: to@example.test\r\n\r\nbody";
    let transport = SendTransport::new(false, false, false, false);
    send_raw_message(raw_send_slot(&transport), Bytes::from(raw.to_vec()), None)
        .await
        .expect("submission succeeds");
    assert_eq!(transport.uploads(), vec![raw.to_vec()]);
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-selected");
    assert!(submit.get("envelope").is_none());
}

#[tokio::test]
async fn an_identity_listing_over_the_server_limit_refuses_the_send_before_any_write() {
    // JMAP cannot page an `ids: null` Identity/get, so a server holding more
    // identities than it will list proves no identity: the send refuses with
    // the unlistable-account reason, neither an ambiguous selection nor a
    // too-large payload.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_limit = Some(1);
    let error = send_raw_message(
        raw_send_slot(&transport),
        Bytes::from_static(b"From: selected@example.test\r\nTo: to@example.test\r\n\r\nbody"),
        None,
    )
    .await
    .expect_err("the listing is refused");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentityListingTooLarge)
    );
    assert_eq!(transport.method_sequence(), ["Identity/get"]);
    // The server's refusal is kept as evidence.
    assert!(
        error.chain().iter().any(|cause| cause.wire().is_some()),
        "{error:?}"
    );
    // A by-id read the server refuses is no listing: it stays the server's
    // too-large refusal, not an unlistable account.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_limit = Some(0);
    let mut request = basic_send_request();
    request.identity = Some(bifrost_types::IdentityId(pq("identity-selected")));
    let error = send_message(raw_send_slot(&transport), 0, None, request)
        .await
        .expect_err("the by-id read is refused");
    assert_eq!(error.unsupported_reason(), None);
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::PayloadTooLarge)
    );
    // A send naming its identity reads it by id, which the limit allows.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_limit = Some(1);
    let mut request = basic_send_request();
    request.identity = Some(bifrost_types::IdentityId(pq("identity-selected")));
    send_message(raw_send_slot(&transport), 0, None, request)
        .await
        .expect("a named identity needs no listing");
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-selected");
}

#[tokio::test]
async fn an_identity_settings_listing_over_the_server_limit_is_unlistable() {
    // The settings listing reads the same `ids: null` Identity/get, so the
    // same server refusal means the same thing: the account cannot be
    // listed, not that the caller sent too much.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_limit = Some(1);
    let error = super::settings::identities_list(Some(raw_send_slot(&transport)))
        .await
        .expect_err("the listing is refused");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentityListingTooLarge)
    );
    assert!(
        error.chain().iter().any(|cause| cause.wire().is_some()),
        "{error:?}"
    );

    let transport = SendTransport::new(false, false, false, false);
    let listed = super::settings::identities_list(Some(raw_send_slot(&transport)))
        .await
        .expect("under the limit the listing succeeds");
    assert!(!listed.is_empty());
}

#[tokio::test]
async fn raw_read_receipt_submits_a_null_reverse_path() {
    let raw: &[u8] = b"From: identity@example.test\r\nTo: Asker <asker@example.test>\r\n\
Cc: asker@EXAMPLE.test, \"other\"@example.test, other@example.test, Asker@example.test\r\n\
MIME-Version: 1.0\r\n\
Content-Type: Multipart/Report;\r\n report-type=\"Disposition-Notification\"; boundary=b\r\n\
\r\n--b\r\nContent-Type: message/disposition-notification\r\n\r\n\
Disposition: manual-action/MDN-sent-manually; displayed\r\n--b--\r\n";
    let transport = SendTransport::new(false, false, false, false);
    send_raw_message(raw_send_slot(&transport), Bytes::from(raw.to_vec()), None)
        .await
        .expect("submission succeeds");
    assert_eq!(transport.uploads(), vec![raw.to_vec()]);
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-primary");
    // RFC 8098 section 3: a receipt's reverse path is null, and RCPT TO
    // names each recipient mailbox once, first spelling kept.
    assert_eq!(submit["envelope"]["mailFrom"]["email"], "");
    let rcpt_to = submit["envelope"]["rcptTo"]
        .as_array()
        .expect("rcptTo")
        .iter()
        .map(|address| address["email"].as_str().unwrap())
        .collect::<Vec<_>>();
    // `"other"` and `other` are one mailbox; `Asker` is not `asker`, since
    // local-part case is the receiving host's to judge.
    assert_eq!(
        rcpt_to,
        [
            "asker@example.test",
            "\"other\"@example.test",
            "Asker@example.test"
        ]
    );
}

#[tokio::test]
async fn raw_read_receipt_with_an_unclear_declaration_is_refused_before_any_call() {
    for raw in [
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report; report-type=disposition-notification; boundary=b\r\n\
Content-Type: text/plain\r\n\r\nx"[..],
        &b"From: identity@example.test\r\n\
Content-Type: multipart/report; report-type=disposition-notification; boundary=b\r\n\r\nx"[..],
        // Parameter order must not decide whether this is a receipt.
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report; report-type=delivery-status;\r\n\
\treport-type=disposition-notification; boundary=b\r\n\r\nx"[..],
        // However the second value is spelled, two report-types are refused.
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report; report-type=delivery-status;\r\n\
\treport-type=\"disposition-notificat\\ion\"; boundary=b\r\n\r\nx"[..],
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report; report-type=delivery-status;\r\n\
\treport-type*0=disposition-noti; report-type*1=fication; boundary=b\r\n\r\nx"[..],
        // `*0` and `*+0` are one section to the RFC 2231 decoder.
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report; report-type*0=delivery-status;\r\n\
\treport-type*+0=disposition-notification; boundary=b\r\n\r\nx"[..],
        // A dropped line could have carried a recipient field.
        &b"From: identity@example.test\r\nTo: asker@example.test\r\nCc other@example.test\r\n\
Content-Type: multipart/report; report-type=disposition-notification; boundary=b\r\n\r\nx"[..],
        // An encoded word is a receipt only to a reader that decodes it.
        &b"From: identity@example.test\r\nTo: asker@example.test\r\n\
Content-Type: multipart/report;\r\n\
\treport-type=\"=?UTF-8?Q?disposition-notification?=\"; boundary=b\r\n\r\nx"[..],
    ] {
        let transport = SendTransport::new(false, false, false, false);
        let error = send_raw_message(raw_send_slot(&transport), Bytes::from(raw.to_vec()), None)
            .await
            .expect_err("an unclear receipt is refused");
        assert!(
            matches!(
                error.kind(),
                bifrost_types::AccountErrorKind::Request(
                    bifrost_types::RequestErrorKind::Malformed
                )
            ),
            "{error:?}"
        );
        assert!(transport.method_sequence().is_empty());
        assert!(transport.uploads().is_empty());
    }
}

#[tokio::test]
async fn an_unreadable_identity_row_blocks_the_default_before_any_write() {
    // The user's own identity is listed and the hint names it, but another
    // row has no usable address: it could be the user's identity too, so
    // the listing proves no default and nothing is uploaded or submitted.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_rows = Some(serde_json::json!([
        {"id": "identity-primary", "email": TEST_SELF_ADDRESS},
        {"id": "identity-garbled", "email": "user@"},
    ]));
    let error = send_raw_message(
        raw_send_slot(&transport),
        Bytes::from_static(b"To: to@example.test\r\n\r\nno author"),
        None,
    )
    .await
    .expect_err("no default identity is provable");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentitySelection)
    );
    assert_eq!(transport.method_sequence(), ["Identity/get"]);
    assert!(transport.uploads().is_empty());
    // A From the readable row covers still selects it.
    send_raw_message(
        raw_send_slot(&transport),
        Bytes::from(
            format!("From: {TEST_SELF_ADDRESS}\r\nTo: to@example.test\r\n\r\nx").into_bytes(),
        ),
        None,
    )
    .await
    .expect("a covered From needs no default");
}

#[tokio::test]
async fn scheduled_draft_returns_the_existing_drafts_submission_handle() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-draft-send");
    let receipt = draft_send(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800)),
        u32::MAX as usize,
    )
    .await
    .expect("the draft was held");
    assert_eq!(
        receipt.id,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(pq(
            "new-submission"
        ),)),
    );
    assert_eq!(
        transport.method_sequence(),
        [
            "EmailSubmission/get",
            "Email/query",
            "Email/get",
            "EmailSubmission/query",
            "Identity/get",
            "Mailbox/get",
            "EmailSubmission/set"
        ]
    );
}

/// The draft door's twin of the structured-send case: an acknowledged
/// schedule with no submission id is scheduled without a handle, and a
/// refused Sent move still names the draft's Email on the receipt.
#[tokio::test]
async fn a_scheduled_draft_with_no_submission_id_keeps_its_staging_record() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-draft-send");
    transport.implicit_answer = "refused";
    transport.submission_reply = Some("missing_submission_id");
    let receipt = draft_send(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800)),
        u32::MAX as usize,
    )
    .await
    .expect("an acknowledged schedule is a queued send");
    assert!(
        matches!(
            &receipt.id,
            bifrost_types::SubmissionRef::ScheduledUnidentified(token) if token.0 == pq("email-old")
        ),
        "{receipt:?}"
    );
    assert_eq!(
        receipt
            .staging
            .as_ref()
            .and_then(|staging| staging.email.clone()),
        Some(bifrost_types::ObjectId(pq("email-old")))
    );
}

#[tokio::test]
async fn submission_regression_immediate_draft_uses_identity_and_implicit_state() {
    let mut transport = SendTransport::new(false, false, true, false);
    transport.implicit_email_state = Some("email-after-draft-send");
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-created-state".into()).await;

    let sent = draft_send(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        None,
        0,
    )
    .await
    .expect("submission succeeds without a post-send probe");

    let calls = transport.calls("EmailSubmission/set");
    let create = &calls[0]["create"]["submit0"];
    assert_eq!(create["identityId"], "identity-primary");
    assert!(create.get("envelope").is_none());
    assert_eq!(sent.id, message_ref("email-old"));
    assert!(matches!(
        sent.sent_copy,
        bifrost_types::SentCopy::Filed { id: Some(ref id) } if id.0 == pq("email-old")
    ));
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-after-draft-send")
    );
    assert_eq!(
        transport.method_sequence(),
        vec![
            "EmailSubmission/get",
            "Email/query",
            "Email/get",
            "EmailSubmission/query",
            "Identity/get",
            "Mailbox/get",
            "EmailSubmission/set"
        ]
    );
    // The create is guarded by the state read before the draft.
    assert_eq!(calls[0]["ifInState"], "submission-state");
}

#[tokio::test]
async fn submission_regression_draft_preflight_refuses_stale_or_missing_email() {
    use bifrost_types::{AccountErrorKind, ResourceKind};

    for (missing, keywords, expected) in [
        (
            false,
            Some(serde_json::json!({"$seen": true})),
            AccountErrorKind::Unsupported(AccountOperation::DraftSend),
        ),
        (
            false,
            None,
            AccountErrorKind::Unsupported(AccountOperation::DraftSend),
        ),
        (
            true,
            None,
            AccountErrorKind::NotFound(ResourceKind::Message),
        ),
    ] {
        let mut transport = SendTransport::new(false, false, false, missing);
        transport.draft_keywords = keywords;
        let error = draft_send(
            crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            )
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            bifrost_types::DraftHandle(pq("email-old")),
            None,
            None,
            0,
        )
        .await
        .expect_err("only an existing draft can be submitted");

        assert_eq!(error.kind(), &expected);
        assert_eq!(error.operation(), Some(AccountOperation::DraftSend));
        assert_eq!(
            error.scope(),
            Some(&ErrorScope::Message {
                id: ObjectId(pq("email-old"))
            })
        );
        assert_eq!(
            transport.method_sequence(),
            ["EmailSubmission/get", "Email/query", "Email/get"]
        );
    }
}

/// A receipt id as the send door mints it: a native id of the `primary`
/// test account is qualified with it; an already qualified id is kept.
fn receipt_id(id: &str) -> String {
    if super::super::foreign::parse_object(id).is_some() {
        id.to_owned()
    } else {
        pq(id)
    }
}

fn message_ref(id: &str) -> bifrost_types::SubmissionRef {
    bifrost_types::SubmissionRef::Message(ObjectId(receipt_id(id)))
}

fn correlation_ref(id: &str) -> bifrost_types::SubmissionRef {
    bifrost_types::SubmissionRef::Correlation(bifrost_types::CorrelationToken(receipt_id(id)))
}

/// The receipt id names the submitted Email as a message unless the implicit
/// `Email/set` answered `notFound` for it. A refused or unconfirmed outcome
/// leaves the Email possibly in place, so the id stays addressable.
#[tokio::test]
async fn submission_regression_receipt_id_and_warning_agree_on_missing_email() {
    let cases = [
        ("applied", None, message_ref("email-created")),
        ("refused", None, message_ref("email-created")),
        ("unanswered", None, message_ref("email-created")),
        ("notfound", None, correlation_ref("email-created")),
    ];
    for (answer, save_to_sent, expected) in cases {
        let receipt = send_with_implicit_answer(answer, save_to_sent).await;
        assert_eq!(receipt.id, expected, "{answer} {save_to_sent:?}");
        if answer == "notfound" && save_to_sent.is_none() {
            let bifrost_types::SentCopy::NotFiled {
                reason: bifrost_types::SentCopyNotFiled::MoveRefused,
                detail: Some(warning),
            } = receipt.sent_copy
            else {
                panic!("a missing Email cannot be filed");
            };
            assert!(warning.message.as_str().contains("was gone"), "{warning:?}");
        }
    }
}

async fn draft_send_declined(
    transport: &SendTransport,
    scheduled: bool,
    origination: Option<SystemTime>,
) -> Result<bifrost_types::SendReceipt, AccountError> {
    draft_send_at(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        Some(false),
        scheduled.then(|| SystemTime::now() + std::time::Duration::from_secs(600)),
        origination,
        3600,
    )
    .await
}

fn declining_transport() -> SendTransport {
    let mut transport = SendTransport::new(false, false, false, false);
    transport
        .placements
        .insert("email-old", serde_json::json!({"drafts": true}));
    transport.implicit_email_state = Some("email-after-draft-send");
    transport
}

/// The patch that takes an Email out of Drafts and keeps its other filings.
fn unfiled(member_of_drafts: bool) -> serde_json::Value {
    let mut patch = serde_json::json!({
        "keywords/$draft": null,
        (format!("keywords/{}", super::retire::CONSUMED_KEYWORD)): true,
    });
    if member_of_drafts {
        patch["mailboxIds/drafts"] = serde_json::Value::Null;
    }
    patch
}

fn leftover(record: Option<&bifrost_types::StagingEmail>) -> Option<(String, StagingOutcome)> {
    record.map(|record| {
        assert_eq!(record.action, StagingAction::RemoveFromDrafts);
        (record.email.clone().expect("named").0, record.outcome)
    })
}

/// A declined draft goes out and leaves Drafts by a write of its own after
/// the submission was accepted: destroyed when Drafts is all it was in,
/// otherwise kept, whole, in the mailboxes the user filed it in.
#[tokio::test]
async fn a_declined_draft_leaves_drafts_and_keeps_its_other_filings() {
    for (mailboxes, write, id) in [
        (
            serde_json::json!({"drafts": true}),
            serde_json::json!("destroy"),
            correlation_ref("email-old"),
        ),
        (
            serde_json::json!({"drafts": true, "projects": true}),
            unfiled(true),
            message_ref("email-old"),
        ),
        (
            serde_json::json!({"projects": true}),
            unfiled(false),
            message_ref("email-old"),
        ),
    ] {
        let mut transport = declining_transport();
        transport.placements.insert("email-old", mailboxes.clone());
        let receipt = draft_send_declined(&transport, false, None)
            .await
            .expect("submission succeeds");
        assert!(matches!(
            receipt.sent_copy,
            bifrost_types::SentCopy::NotRequested
        ));
        assert_eq!(receipt.id, id, "{mailboxes}");
        assert!(receipt.staging.is_none() && receipt.source_draft.is_none());
        let submission = &transport.calls("EmailSubmission/set")[0];
        assert!(submission.get("onSuccessDestroyEmail").is_none());
        // Held by the submission itself, so a cancel has it to give back.
        let mut hold = submission["onSuccessUpdateEmail"]["#submit0"].clone();
        assert_eq!(hold["keywords/$bifrost-held"], true);
        let hold = hold.as_object_mut().unwrap();
        assert_eq!(hold.len(), 4);
        hold.retain(|path, _| path.starts_with("keywords/$bifrost-"));
        let mut write = write;
        if let Some(write) = write.as_object_mut() {
            write.extend(
                hold.keys()
                    .map(|path| (path.clone(), serde_json::Value::Null)),
            );
        }
        assert_eq!(transport.writes_to("email-old"), [write], "{mailboxes}");
        assert_eq!(transport.calls("Email/set")[0]["ifInState"], "email-state");
    }
}

/// A cleanup that did not finish never fails the accepted send and never
/// points at `draft_discard`. A destroy whose answer was lost is read back.
#[tokio::test]
async fn a_declined_drafts_unfinished_cleanup_rides_the_receipt() {
    let mut transport = declining_transport();
    transport.write_refused = vec!["email-old"];
    let receipt = draft_send_declined(&transport, false, None)
        .await
        .expect("the message was sent");
    assert_eq!(receipt.id, message_ref("email-old"));
    assert_eq!(
        leftover(receipt.staging.as_ref()),
        Some((pq("email-old"), StagingOutcome::Refused))
    );
    assert!(receipt.draft_discard.is_none() && receipt.source_draft.is_none());

    let transport = declining_transport();
    transport
        .destroys_lost
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let receipt = draft_send_declined(&transport, false, None)
        .await
        .expect("the message was sent");
    assert_eq!(receipt.id, correlation_ref("email-old"));
    assert!(receipt.staging.is_none());
}

/// Without a Drafts mailbox a working copy cannot be told from a filing, so
/// a decline is refused before anything is sent; it needs no Sent mailbox.
#[tokio::test]
async fn a_declined_draft_needs_a_drafts_mailbox_and_no_sent_mailbox() {
    let mut transport = declining_transport();
    transport.mailbox_rows = Some(serde_json::json!([
        {"id": "sent", "name": "Sent", "role": "sent"}
    ]));
    let error = draft_send_declined(&transport, false, None)
        .await
        .expect_err("no Drafts role");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::MissingMailboxRole)
    );
    assert!(transport.calls("EmailSubmission/set").is_empty());

    transport.mailbox_rows = Some(serde_json::json!([
        {"id": "drafts", "name": "Drafts", "role": "drafts"}
    ]));
    draft_send_declined(&transport, false, None)
        .await
        .expect("no Sent mailbox is needed");
}

/// A restamped declined send removes the draft first and its staging Email
/// only then: while the draft can still be sent, the staging Email is what
/// proves the message went out.
#[tokio::test]
async fn a_declined_restamped_send_keeps_its_evidence_until_the_draft_is_retired() {
    let transport = declining_transport();
    let receipt = draft_send_declined(&transport, false, Some(pressed_send()))
        .await
        .expect("sent");
    assert_eq!(receipt.id, correlation_ref("email-created"));
    let destroyed = transport
        .calls("Email/set")
        .iter()
        .map(|call| call["destroy"][0].clone())
        .collect::<Vec<_>>();
    assert_eq!(destroyed, ["email-old", "email-created"]);
    assert_eq!(
        transport.calls("EmailSubmission/set")[0]["onSuccessUpdateEmail"]["#submit0"],
        acceptance()
    );

    let mut transport = declining_transport();
    transport.write_refused = vec!["email-old"];
    let receipt = draft_send_declined(&transport, false, Some(pressed_send()))
        .await
        .expect("sent");
    assert_eq!(receipt.id, message_ref("email-created"));
    assert_eq!(
        leftover(receipt.source_draft.as_ref()),
        Some((pq("email-old"), StagingOutcome::Refused))
    );
    assert_eq!(
        leftover(receipt.staging.as_ref()),
        Some((pq("email-created"), StagingOutcome::Deferred))
    );
    assert!(
        !transport
            .writes_to("email-created")
            .contains(&"destroy".into())
    );
}

/// The part of a submission's patch that records its acceptance on the staging
/// Email of `email-old`.
fn acceptance() -> serde_json::Value {
    serde_json::json!({
        (format!("keywords/{}", accepted_marker(None))): true,
        (format!("keywords/{}", placeholder())): null,
    })
}

/// The accepted marker of a staging Email, naming `submission`.
fn accepted_marker(submission: Option<&str>) -> String {
    marker_for(STORED_DRAFT, submission)
}

/// The accepted marker of a staging Email made from the draft `message`.
fn marker_for(message: &[u8], submission: Option<&str>) -> String {
    let carrier = submission.map_or(super::held_send::Carrier::Accepted, carried_by);
    super::staged_send::accepted_keyword(&super::staged_send::DraftCheck::of(message), &carrier)
        .as_str()
        .to_owned()
}

fn placeholder() -> String {
    super::staged_send::placeholder_keyword(&super::staged_send::DraftCheck::of(STORED_DRAFT))
        .as_str()
        .to_owned()
}

/// The keyword linking a staging Email to the draft `id` of the primary
/// account.
fn link_to(id: &str) -> String {
    let mail = send_account(SendTransport::new(false, false, false, false));
    super::staged_send::staging_keyword(&mail, &EmailId::new(id))
        .as_str()
        .to_owned()
}

fn carried_by(submission: &str) -> super::held_send::Carrier {
    super::held_send::Carrier::named(&crate::email_submission::EmailSubmissionId::new(submission))
}

/// The keywords of the Email `id` held in Drafts for `carrier`.
fn hold_marks(id: &str, carrier: &super::held_send::Carrier) -> Vec<String> {
    let mut patch = crate::email::EmailPatch::default();
    super::held_send::hold_stored(
        &mut patch,
        &EmailId::new(id),
        &crate::mailbox::MailboxId::new("drafts"),
        carrier,
    );
    serde_json::to_value(&patch)
        .unwrap()
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, on)| **on == true)
        .filter_map(|(path, _)| path.strip_prefix("keywords/").map(ToOwned::to_owned))
        .collect()
}

fn keyword_row(keywords: impl IntoIterator<Item = String>) -> serde_json::Value {
    keywords
        .into_iter()
        .map(|keyword| (keyword, true.into()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// One staging Email, `email-staged`, beside its draft `email-old`. No pending
/// or final submission names it, and `canceled` is the one that does.
fn unlisted_staging(
    keywords: Vec<String>,
    mailboxes: serde_json::Value,
    canceled: Option<&'static str>,
) -> SendTransport {
    let mut transport = declining_transport();
    transport.stagings = vec!["email-staged".into()];
    transport.submission_query_total = true;
    if let Some(id) = canceled {
        transport.held_statuses = vec!["canceled"];
        transport.original_ids = vec![id];
        transport.submission_get = Some((
            serde_json::json!([{"id": id, "emailId": "email-staged", "undoStatus": "canceled"}]),
            serde_json::json!([]),
        ));
    }
    transport
        .keyword_rows
        .insert("email-staged", keyword_row(keywords));
    transport.placements.insert("email-staged", mailboxes);
    transport
}

/// Once the server lists no pending or final submission of a staging Email,
/// what the Email records decides. Accepted and not withdrawn, the earlier send
/// is completed and nothing goes out again, wherever the user keeps the copy.
/// Its own carrier canceled, the draft is sent and the copy no longer speaks
/// for it. A cancel that may be another submission's stops the send for good.
#[tokio::test]
async fn a_draft_whose_send_is_no_longer_listed_goes_out_only_if_it_was_stopped() {
    use super::held_send::Carrier;
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Outcome {
        Completed,
        Refused,
        Sent,
    }
    use Outcome::{Completed, Refused, Sent};
    let drafts = || serde_json::json!({"drafts": true});
    let sent = || serde_json::json!({"sent": true});
    let filed = |marker: String| [links_for("email-old"), vec![marker]].concat();
    let held =
        |carrier: &Carrier| [links_for("email-old"), hold_marks("email-staged", carrier)].concat();
    let accepted = |submission| accepted_marker(submission);
    for (name, keywords, mailboxes, canceled, outcome, writes) in [
        ("filed", filed(accepted(None)), sent(), None, Completed, 0),
        (
            "archived",
            filed(accepted(None)),
            serde_json::json!({"archive": true}),
            None,
            Completed,
            0,
        ),
        (
            "held",
            [held(&Carrier::Unknown), vec![accepted(None)]].concat(),
            drafts(),
            None,
            Completed,
            0,
        ),
        (
            "held after a claim, its marker refused",
            held(&Carrier::Accepted),
            drafts(),
            None,
            Completed,
            0,
        ),
        (
            "held, moved to an earlier time",
            held(&carried_by("replacement")),
            drafts(),
            Some("original"),
            Completed,
            0,
        ),
        (
            "filed, moved to an earlier time",
            filed(accepted(Some("replacement"))),
            sent(),
            Some("original"),
            Completed,
            0,
        ),
        (
            "held, some cancel",
            held(&Carrier::Accepted),
            drafts(),
            Some("original"),
            Refused,
            0,
        ),
        (
            "filed, some cancel",
            filed(accepted(None)),
            sent(),
            Some("original"),
            Refused,
            0,
        ),
        (
            "held, cancelled",
            held(&carried_by("original")),
            drafts(),
            Some("original"),
            Sent,
            1,
        ),
        (
            "filed, cancelled",
            filed(accepted(Some("original"))),
            sent(),
            Some("original"),
            Sent,
            1,
        ),
        (
            "never accepted",
            filed(placeholder()),
            drafts(),
            None,
            Sent,
            0,
        ),
        (
            "accepted for another message",
            vec![
                link_to("email-old"),
                marker_for(ANOTHER_MESSAGE, Some("replacement")),
            ],
            sent(),
            None,
            Sent,
            0,
        ),
        (
            "made a draft by the user",
            [filed(accepted(None)), vec!["$draft".to_owned()]].concat(),
            drafts(),
            None,
            Sent,
            0,
        ),
    ] {
        let on_hold = keywords.contains(&"$bifrost-held".to_owned());
        let transport = unlisted_staging(keywords.clone(), mailboxes, canceled);
        let result = draft_send_against(&transport).await;
        assert_eq!(
            transport.calls("EmailSubmission/set").is_empty(),
            outcome != Sent,
            "{name}"
        );
        let touched = transport.writes_to("email-staged");
        assert_eq!(touched.len(), writes, "{name}: {touched:?}");
        match outcome {
            Completed => {
                let receipt = result.expect("the earlier send is reported");
                assert_eq!(receipt.id, message_ref("email-staged"), "{name}");
                assert_eq!(transport.writes_to("email-old"), ["destroy"], "{name}");
                assert_eq!(
                    receipt
                        .staging
                        .is_some_and(|staging| { staging.outcome == StagingOutcome::NotAttempted }),
                    on_hold,
                    "{name}"
                );
            }
            Refused => {
                // Not a conflict: an outbox would try that again.
                assert_eq!(
                    result.unwrap_err().unsupported_reason(),
                    Some(bifrost_types::UnsupportedReason::RequestShape),
                    "{name}"
                );
                assert!(transport.calls("Email/set").is_empty(), "{name}");
            }
            Sent => {
                result.expect("the draft goes out");
                if on_hold {
                    assert_eq!(touched, ["destroy"], "{name}");
                } else if let [write] = &touched[..] {
                    // It stays where it is and names the draft no more, or the
                    // cancel would read as a delivery once it is unlisted too.
                    let off: serde_json::Map<_, _> = keywords
                        .iter()
                        .map(|keyword| (format!("keywords/{keyword}"), serde_json::Value::Null))
                        .collect();
                    assert_eq!(*write, serde_json::Value::Object(off), "{name}");
                }
            }
        }
    }
}

/// A staging Email whose draft could not be retired names its submission, since
/// it may have to prove the send after the server forgot it.
#[tokio::test]
async fn a_staging_email_beside_its_draft_names_its_submission() {
    for (declined, scheduled) in [(false, false), (true, false), (true, true)] {
        for status in ["final", "pending"] {
            let mut transport = declining_transport();
            transport.accepted_status = status;
            transport.write_refused = vec!["email-old"];
            let receipt = if declined {
                draft_send_declined(&transport, scheduled, Some(pressed_send())).await
            } else {
                draft_send_stamped(&transport, Some(pressed_send())).await
            }
            .expect("sent");
            assert!(receipt.source_draft.is_some());
            let writes = transport.writes_to("email-created");
            let [write] = &writes[..] else {
                panic!("{declined} {status}: {writes:?}");
            };
            let named = accepted_marker(Some("new-submission"));
            let hint = named.rsplit_once('-').unwrap().1;
            let on: Vec<_> = write
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, on)| **on == true)
                .map(|(path, _)| path.clone())
                .collect();
            let [on] = &on[..] else {
                panic!("one keyword for another: {write}");
            };
            assert!(on.ends_with(hint), "{on}");
            assert_eq!(on.starts_with("keywords/$bifrost-hold-"), declined, "{on}");
            assert_eq!(*on == format!("keywords/{named}"), !declined, "{on}");
        }
    }
}

/// A reschedule names its replacement on a filed staging Email too. One that
/// did not withdraw the submission it was for leaves that name only if the
/// Email had it before: the submission may be another client's, sent after
/// bifrost's own or in its place. Without a name the acceptance stays recorded.
#[tokio::test]
async fn a_reschedule_keeps_the_carrier_of_a_staging_email_true() {
    for (refused, unnamed, before, after) in [
        (false, false, "old-submission", Some("new-submission")),
        (false, true, "old-submission", None),
        (true, false, "old-submission", Some("old-submission")),
        (true, false, "another", None),
    ] {
        for (name, mut transport) in payloads_beside_their_draft() {
            let mut keywords = source_links();
            if name == "held" {
                keywords.extend(hold_marks("email-old", &carried_by(before)));
            } else {
                keywords.push(accepted_marker(Some(before)));
            }
            if unnamed {
                transport.submission_reply = Some("missing_submission_id");
            }
            transport
                .keyword_rows
                .insert("email-old", keyword_row(keywords));
            transport.fail_cancel = refused;
            assert_eq!(
                reschedule_against(&transport).await.is_err(),
                refused || unnamed
            );
            let mail = send_account(transport.clone());
            let seen = super::schedule_claim::read(&mail, &EmailId::new("email-old"))
                .await
                .unwrap()
                .unwrap();
            assert!(seen.is_free());
            assert_eq!(
                seen.carrier,
                after.map_or(super::held_send::Carrier::Accepted, carried_by),
                "{name}, refused {refused}, unnamed {unnamed}, {before}"
            );
        }
    }
}

/// A declined copy the server never named cannot be removed or addressed, nor
/// checked before the draft is retired: the receipt says both stay.
#[tokio::test]
async fn an_unnamed_declined_copy_is_reported_without_a_target() {
    let mut transport = declining_transport();
    transport.submission_reply = Some("missing_email_id");
    let receipt = draft_send_declined(&transport, false, Some(pressed_send()))
        .await
        .expect("sent");
    let staging = receipt.staging.expect("reported");
    assert!(staging.email.is_none());
    assert_eq!(staging.action, StagingAction::RemoveFromDrafts);
    assert_eq!(staging.outcome, StagingOutcome::Deferred);
    assert_eq!(
        leftover(receipt.source_draft.as_ref()),
        Some((pq("email-old"), StagingOutcome::NotAttempted))
    );
    assert!(transport.calls("Email/set").is_empty());
}

/// The draft is retired only while the Email sent in its place still stands
/// for it. Once another client cancelled the send, a draft door may have
/// removed that Email, and the draft is the last copy of a message that never
/// went out.
#[tokio::test]
async fn a_draft_is_not_retired_once_its_payload_is_gone() {
    for returned in [false, true] {
        let mut transport = declining_transport();
        if returned {
            // Given back to the user, it no longer names the draft.
            transport
                .keyword_rows
                .insert("email-created", serde_json::json!({"$draft": true}));
        } else {
            transport
                .destroyed
                .lock()
                .unwrap()
                .push(serde_json::json!("email-created"));
        }
        let receipt = draft_send_declined(&transport, false, Some(pressed_send()))
            .await
            .expect("accepted");
        assert!(transport.calls("Email/set").is_empty());
        assert_eq!(
            leftover(receipt.source_draft.as_ref()),
            Some((pq("email-old"), StagingOutcome::NotAttempted))
        );
    }
}

/// Sending a draft beside the held payload of its cancelled send takes the
/// payload away first, so the sweep cannot offer the message again later.
#[tokio::test]
async fn sending_a_draft_again_removes_its_withdrawn_payload() {
    for (filed, refused) in [(false, false), (true, true)] {
        let transport = unlisted_staging(
            hold_marks("email-staged", &carried_by("original")),
            if filed {
                serde_json::json!({"drafts": true, "projects": true})
            } else {
                serde_json::json!({"drafts": true})
            },
            Some("original"),
        );
        let sent = draft_send_against(&transport).await;
        assert_eq!(sent.is_err(), refused);
        assert_eq!(transport.calls("EmailSubmission/set").is_empty(), refused);
        assert_eq!(
            transport.writes_to("email-staged"),
            if refused { vec![] } else { vec!["destroy"] }
        );
    }
}

/// A replay whose role listing failed knows no Drafts mailbox, which is not
/// an account without one: it writes nothing and reports both leftovers.
#[tokio::test]
async fn a_replay_that_cannot_read_the_roles_reports_what_it_left() {
    let mut transport = declining_transport();
    transport.stagings = vec!["email-staged".into()];
    transport.staging_sent = true;
    transport.drop_mailbox_get = true;
    transport
        .keyword_rows
        .insert("email-staged", serde_json::json!({"$bifrost-held": true}));
    let receipt = draft_send_against(&transport).await.expect("already sent");
    assert!(transport.calls("Email/set").is_empty());
    assert_eq!(
        leftover(receipt.source_draft.as_ref()),
        Some((pq("email-old"), StagingOutcome::NotAttempted))
    );
    assert_eq!(
        leftover(receipt.staging.as_ref()),
        Some((pq("email-staged"), StagingOutcome::Deferred))
    );
}

/// Whether or not a Sent copy is kept, a restamped send never takes the
/// user's own draft out of a mailbox other than Drafts.
#[tokio::test]
async fn a_restamped_send_keeps_the_draft_where_else_it_is_filed() {
    for declined in [false, true] {
        let mut transport = declining_transport();
        transport.placements.insert(
            "email-old",
            serde_json::json!({"drafts": true, "projects": true}),
        );
        if declined {
            draft_send_declined(&transport, false, Some(pressed_send())).await
        } else {
            draft_send_stamped(&transport, Some(pressed_send())).await
        }
        .expect("sent");
        assert_eq!(transport.writes_to("email-old"), [unfiled(true)]);
    }

    // With no Drafts role nothing says the draft is only a working copy.
    let mut transport = declining_transport();
    transport.mailbox_rows = Some(serde_json::json!([
        {"id": "sent", "name": "Sent", "role": "sent"}
    ]));
    transport
        .placements
        .insert("email-old", serde_json::json!({"projects": true}));
    draft_send_stamped(&transport, Some(pressed_send()))
        .await
        .expect("sent");
    assert_eq!(transport.writes_to("email-old"), [unfiled(false)]);
}

/// A scheduled declined draft becomes the held Email of its schedule, by the
/// submission's own patch. Where that did not confirm, the door holds it by a
/// write of its own, and reports a server that refuses this one too.
#[tokio::test]
async fn a_scheduled_declined_draft_is_held_in_place() {
    for (answer, refused, expected) in [
        ("applied", false, None),
        ("refused", false, None),
        ("unanswered", false, None),
        ("refused", true, Some(StagingOutcome::Refused)),
    ] {
        let mut transport = declining_transport();
        transport.implicit_answer = answer;
        transport.accepted_status = "pending";
        if refused {
            transport.write_refused = vec!["email-old"];
        }
        let receipt = draft_send_declined(&transport, true, None)
            .await
            .expect("scheduled");
        assert!(matches!(
            receipt.id,
            bifrost_types::SubmissionRef::Scheduled(_)
        ));
        assert!(matches!(
            receipt.sent_copy,
            bifrost_types::SentCopy::NotRequested
        ));
        assert_eq!(
            leftover(receipt.staging.as_ref()),
            expected.map(|outcome| (pq("email-old"), outcome)),
            "{answer}"
        );
        let bound = transport.writes_to("email-old").pop().unwrap();
        if answer != "applied" {
            assert_eq!(bound["keywords/$bifrost-held"], true);
            assert_eq!(bound["keywords/$draft"], serde_json::Value::Null);
        }
        let patch = &transport.calls("EmailSubmission/set")[0]["onSuccessUpdateEmail"]["#submit0"];
        assert_eq!(patch["mailboxIds/drafts"], true);
        assert_eq!(patch["keywords/$draft"], serde_json::Value::Null);
        assert_eq!(patch["keywords/$bifrost-held"], true);
        assert_eq!(patch.as_object().unwrap().len(), 4, "and its digest");
    }
}

/// A restamped scheduled declined draft holds its staging Email from the
/// import on, linked to the draft it replaced, which is retired at once.
#[tokio::test]
async fn a_scheduled_declined_restamped_draft_holds_its_staging_email() {
    let mut transport = declining_transport();
    transport.accepted_status = "pending";
    transport.draft_keywords = Some(serde_json::json!({"$draft": true, "$flagged": true}));
    let receipt = draft_send_declined(&transport, true, Some(pressed_send()))
        .await
        .expect("scheduled");
    assert!(receipt.staging.is_none() && receipt.source_draft.is_none());
    let import = transport.calls("Email/import")[0]["emails"]["i0"].clone();
    let uploaded = String::from_utf8(transport.uploads()[0].clone()).unwrap();
    let message_id = uploaded
        .lines()
        .find_map(|line| line.strip_prefix("Message-ID: <"))
        .and_then(|rest| rest.strip_suffix('>'))
        .expect("a minted Message-ID");
    let [link, name] = &links_for("email-old")[..] else {
        panic!("a link and a name");
    };
    let [hold, digest] =
        super::held_send::hold_keywords(message_id, &crate::mailbox::MailboxId::new("drafts"));
    assert_eq!(
        import["keywords"],
        serde_json::json!({
            "$seen": true,
            hold.as_str(): true,
            digest.as_str(): true,
            (link.as_str()): true,
            (name.as_str()): true,
            (placeholder()): true,
            "$flagged": true,
        })
    );
    // Acceptance moves the Email state without a keyword more than the import.
    assert_eq!(
        transport.calls("EmailSubmission/set")[0]["onSuccessUpdateEmail"]["#submit0"],
        acceptance()
    );
    assert_eq!(import["mailboxIds"], serde_json::json!({"drafts": true}));
    assert_eq!(transport.writes_to("email-old"), ["destroy"]);
    // The answer named the submission, and the hold names it now.
    let named = super::held_send::digest_keyword(
        digest.as_str().strip_prefix("$bifrost-hold-").unwrap(),
        &carried_by("new-submission"),
    );
    assert_eq!(
        transport.writes_to("email-created"),
        [serde_json::json!({
            (format!("keywords/{}", digest.as_str())): null,
            (format!("keywords/{}", named.as_str())): true,
        })]
    );
}

/// The original row decides even when the repeated call asks for the
/// opposite mode. Losing that row never creates a new schedule.
#[tokio::test]
async fn a_filed_replay_reports_only_the_original_future_schedule() {
    use bifrost_types::{ScheduledSendHandle, SubmissionRef};
    let future = Some("2100-01-01T00:00:00Z");
    for (status, at, scheduled) in [
        ("pending", future, true),
        ("pending", Some("2001-01-01T00:00:00Z"), false),
        ("pending", None, false),
        ("final", future, false),
        ("canceled", future, false),
        ("unstored", future, false),
    ] {
        let mut transport = unlisted_staging(
            links_for("email-old"),
            serde_json::json!({"sent": true}),
            None,
        );
        transport.staging_sent = true;
        transport.accepted_status = status;
        transport.staged_send_at = at;
        let receipt = draft_send_declined(&transport, !scheduled, None)
            .await
            .unwrap();
        let expected = if scheduled {
            SubmissionRef::Scheduled(ScheduledSendHandle(pq("staged-submission")))
        } else {
            SubmissionRef::Message(ObjectId(pq("email-staged")))
        };
        assert_eq!(receipt.id, expected, "{status} {at:?}");
        assert!(matches!(
            receipt.sent_copy,
            bifrost_types::SentCopy::Filed { .. }
        ));
        assert!(transport.calls("EmailSubmission/set").is_empty());
        assert!(transport.writes_to("email-staged").is_empty());
    }
}

#[tokio::test]
async fn a_held_replay_without_a_submission_row_never_invents_a_handle() {
    let mut transport = unlisted_staging(
        [
            links_for("email-old"),
            hold_marks("email-staged", &super::held_send::Carrier::Unknown),
        ]
        .concat(),
        serde_json::json!({"drafts": true}),
        None,
    );
    // The query lists the submission, but the server purges it before
    // the get. The replay requests a future send, so falling back to
    // its arguments would give the user a handle for the vanished row.
    transport.staging_sent = true;
    transport.accepted_status = "unstored";
    let receipt = draft_send_declined(&transport, true, None).await.unwrap();
    assert!(
        transport
            .calls("EmailSubmission/get")
            .iter()
            .any(|get| get["ids"] == serde_json::json!(["staged-submission"]))
    );
    assert_eq!(receipt.id, message_ref("email-staged"));
    assert_eq!(
        leftover(receipt.staging.as_ref()),
        Some((pq("email-staged"), StagingOutcome::NotAttempted))
    );
    assert!(transport.writes_to("email-staged").is_empty());
    assert!(transport.calls("EmailSubmission/set").is_empty());
}

/// A replayed declined send completes by what the staging Email records,
/// whatever this call asks: nothing is sent, the draft goes, then the copy
/// once the send is final. A copy without the record is never removed.
#[tokio::test]
async fn a_replayed_declined_send_is_completed_by_its_own_record() {
    for (recorded, status) in [(true, "final"), (true, "pending"), (false, "final")] {
        let mut transport = declining_transport();
        transport.accepted_status = status;
        transport
            .placements
            .insert("email-staged", serde_json::json!({"drafts": true}));
        transport.stagings = vec!["email-staged".into()];
        transport.staging_sent = true;
        let keywords = if recorded {
            hold_marks("email-staged", &super::held_send::Carrier::Unknown)
        } else {
            vec!["$seen".to_owned()]
        };
        transport
            .keyword_rows
            .insert("email-staged", keyword_row(keywords));
        let receipt = if recorded {
            draft_send_against(&transport).await
        } else {
            draft_send_declined(&transport, false, None).await
        }
        .expect("the earlier send is reported");
        assert!(transport.calls("EmailSubmission/set").is_empty());
        assert_eq!(transport.writes_to("email-old"), ["destroy"]);
        assert_eq!(
            matches!(receipt.sent_copy, bifrost_types::SentCopy::NotRequested),
            recorded
        );
        let writes = transport.writes_to("email-staged");
        assert_eq!(writes.len(), usize::from(recorded));
        if recorded {
            // A submission found by a query proves that one was accepted, and
            // not that its cancel would be the withdrawal of this message.
            let [_, unnamed] =
                &hold_marks("email-staged", &super::held_send::Carrier::Accepted)[..]
            else {
                panic!("the hold keyword and its digest");
            };
            assert_eq!(
                writes[0][format!("keywords/{unnamed}")] == true,
                status == "pending"
            );
        }
    }
}

/// Between a reschedule's cancel and its replacement no submission names the
/// staging Email. The draft behind it must not go out then, or the message
/// is sent twice.
#[tokio::test]
async fn a_draft_whose_staging_email_is_being_rescheduled_is_not_sent() {
    for marker in [
        "$bifrost-withdrawn-0000000000000001-1",
        "$bifrost-dispatching-0000000000000001",
        "$bifrost-rescheduling",
    ] {
        let mut transport = declining_transport();
        transport.stagings = vec!["email-staged".into()];
        transport
            .keyword_rows
            .insert("email-staged", serde_json::json!({ marker: true }));
        let error = draft_send_against(&transport)
            .await
            .expect_err("the earlier send is not settled");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::ConcurrencyConflict
        );
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

/// A sent draft kept for its other filing is no draft again, even when a
/// stale flag write puts `$draft` back.
#[tokio::test]
async fn a_consumed_draft_is_never_sent_again() {
    let mut transport = declining_transport();
    transport.keyword_rows.insert(
        "email-old",
        serde_json::json!({"$draft": true, (super::retire::CONSUMED_KEYWORD): true}),
    );
    let error = draft_send_against(&transport)
        .await
        .expect_err("already sent");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::RequestShape)
    );
    assert!(transport.calls("EmailSubmission/set").is_empty());
}

/// The keywords of a payload sent in place of the draft `source-draft`.
fn source_links() -> Vec<String> {
    links_for("source-draft")
}

fn links_for(id: &str) -> Vec<String> {
    let check = super::staged_send::DraftCheck::of(STORED_DRAFT);
    let name = super::staged_send::source_keyword(&check, &EmailId::new(id)).unwrap();
    vec![link_to(id), name.as_str().to_owned()]
}

/// The name lets a door retire another Email, so anything short of one
/// consistent answer from this account names nothing. A draft of another
/// account can have the same id, and a copied payload keeps its keywords.
#[test]
fn a_payload_names_its_draft_only_when_every_keyword_agrees() {
    use super::staged_send::{
        DraftCheck, Source, placeholder_keyword, source_keyword, source_of, staging_keyword,
        unbound_keyword,
    };
    let mail = send_account(SendTransport::new(false, false, false, false));
    let elsewhere = crate::sync::registry::Slot::new(mail.client().clone(), "shared");
    let payload = EmailId::new("payload");
    let draft = EmailId::new("Draft-1");
    let check = DraftCheck::of(STORED_DRAFT);
    let link = staging_keyword(&mail, &draft);
    let name = source_keyword(&check, &draft).unwrap();
    let other = source_keyword(&check, &EmailId::new("draft-1")).unwrap();
    let named = vec![link.clone(), name.clone()];
    assert_eq!(source_of(&mail, &[], &payload), Source::Itself);
    assert_eq!(
        source_of(&mail, &named, &payload),
        Source::Draft(draft.clone(), check.clone())
    );
    assert_eq!(source_of(&mail, &named, &draft), Source::Unproven);
    assert_eq!(source_of(&elsewhere, &named, &payload), Source::Unproven);
    for links in [
        vec![link.clone()],
        vec![name.clone()],
        vec![link.clone(), other.clone()],
        vec![link.clone(), name.clone(), other],
        vec![unbound_keyword(&draft), name.clone()],
        vec![
            link.clone(),
            name.clone(),
            placeholder_keyword(&DraftCheck::of(ANOTHER_MESSAGE)),
        ],
        vec![link, name, staging_keyword(&mail, &EmailId::new("draft-2"))],
    ] {
        assert_eq!(source_of(&mail, &links, &payload), Source::Unproven);
    }
    assert!(source_keyword(&check, &EmailId::new("a".repeat(111))).is_some());
    assert!(source_keyword(&check, &EmailId::new("a".repeat(112))).is_none());
}

/// A copy of a sent message keeps its keywords, and the id of the draft it was
/// sent in place of can be another draft's in another account or on another
/// server. That draft was never sent. It goes out, and nothing the copy says or
/// anybody did with it stops or removes it.
#[tokio::test]
async fn a_copy_of_another_drafts_send_never_passes_for_this_ones() {
    let elsewhere = {
        let mail = send_account(SendTransport::new(false, false, false, false));
        let shared: MailAccount = crate::sync::registry::Slot::new(mail.client().clone(), "shared");
        super::staged_send::staging_keyword(&shared, &EmailId::new("email-old"))
            .as_str()
            .to_owned()
    };
    let moved = |marks: Vec<String>| [vec![link_to("email-old")], marks].concat();
    let name = links_for("email-old").remove(1);
    for (case, keywords, live) in [
        (
            "of another account, submitted here",
            vec![elsewhere, accepted_marker(None)],
            true,
        ),
        ("moved", moved(vec![accepted_marker(None)]), false),
        ("moved, submitted here", moved(vec![placeholder()]), true),
        (
            "moved, a schedule's",
            moved(vec![name.clone(), accepted_marker(Some("gone"))]),
            false,
        ),
        (
            "moved under a claim",
            moved(vec![
                name,
                "$bifrost-rescheduling".to_owned(),
                "$bifrost-dispatching-0000000000000001".to_owned(),
            ]),
            false,
        ),
    ] {
        let mut transport = unlisted_staging(keywords, serde_json::json!({"sent": true}), None);
        transport.staging_sent = live;
        // The link alone tells a copy from another account.
        if case.starts_with("moved") {
            transport.messages.insert("email-old", ANOTHER_MESSAGE);
        }
        let receipt = draft_send_against(&transport).await.expect("sent");
        assert_eq!(receipt.id, message_ref("email-old"), "{case}");
        assert_eq!(transport.calls("EmailSubmission/set").len(), 1, "{case}");
        assert!(transport.writes_to("email-staged").is_empty(), "{case}");
        assert!(transport.writes_to("email-old").is_empty(), "{case}");
    }
}

/// A claimed staging Email of bifrost 0.2 with another message is a copy, or
/// this draft's own schedule, repaired by the server on import, between its
/// cancel and its replacement. Sending the draft could then send the message
/// twice, and no retry would ever tell. So the refusal is final.
#[tokio::test]
async fn a_legacy_claim_on_another_message_refuses_the_send_for_good() {
    let link = super::staged_send::unbound_keyword(&EmailId::new("email-old"));
    for (message, reason) in [
        (
            ANOTHER_MESSAGE,
            Some(bifrost_types::UnsupportedReason::RequestShape),
        ),
        // The schedule of this draft: a later try can go through.
        (STORED_DRAFT, None),
    ] {
        let mut transport = unlisted_staging(
            vec![
                link.as_str().to_owned(),
                "$bifrost-rescheduling".into(),
                "$bifrost-dispatching-0000000000000001".into(),
            ],
            serde_json::json!({"sent": true}),
            None,
        );
        transport.messages.insert("email-staged", message);
        let error = draft_send_against(&transport)
            .await
            .expect_err("the claimed Email may be this draft's send");
        assert_eq!(error.unsupported_reason(), reason);
        assert!(transport.calls("EmailSubmission/set").is_empty());
        assert!(transport.calls("Email/set").is_empty());
    }
}

/// A staging Email of bifrost 0.2 names no account and states no check. A
/// submission of it completes the send of the draft only if its message is the
/// draft's. Any other one refuses for good, and nothing is removed.
#[tokio::test]
async fn a_link_without_a_check_completes_only_a_send_of_this_message() {
    let link = super::staged_send::unbound_keyword(&EmailId::new("email-old"));
    for (keywords, message, ours) in [
        (vec![link.as_str().to_owned()], STORED_DRAFT, true),
        (vec![link.as_str().to_owned()], ANOTHER_MESSAGE, false),
        (vec![link_to("email-old")], ANOTHER_MESSAGE, false),
        // The marker of a build that hashed ids into it is no check.
        (
            vec![link.as_str().to_owned(), marker_for(b"an id", None)],
            STORED_DRAFT,
            true,
        ),
        // Two checks: which of them was copied here is not known.
        (
            vec![
                link_to("email-old"),
                accepted_marker(None),
                marker_for(ANOTHER_MESSAGE, None),
            ],
            STORED_DRAFT,
            false,
        ),
    ] {
        let mut transport =
            unlisted_staging(keywords.clone(), serde_json::json!({"sent": true}), None);
        transport.staging_sent = true;
        transport.messages.insert("email-staged", message);
        let result = draft_send_against(&transport).await;
        assert!(transport.calls("EmailSubmission/set").is_empty());
        if ours {
            assert_eq!(result.expect("sent").id, message_ref("email-staged"));
            assert_eq!(transport.writes_to("email-old"), ["destroy"]);
        } else {
            assert_eq!(
                result.unwrap_err().unsupported_reason(),
                Some(bifrost_types::UnsupportedReason::RequestShape),
                "{keywords:?}"
            );
            assert!(transport.calls("Email/set").is_empty(), "{keywords:?}");
        }
    }
}

/// A staging Email that lost its check behind the send that made it still has
/// its draft retired, and gets the marker back where that fails.
#[tokio::test]
async fn a_send_knows_its_staging_email_without_the_marker() {
    for refused in [false, true] {
        let mut transport = declining_transport();
        transport
            .placements
            .insert("email-created", serde_json::json!({"sent": true}));
        transport
            .keyword_rows
            .insert("email-created", keyword_row([link_to("email-old")]));
        transport.implicit_answer = "refused";
        if refused {
            transport.write_refused = vec!["email-old"];
        }
        let receipt = draft_send_stamped(&transport, Some(pressed_send()))
            .await
            .expect("sent");
        assert_eq!(receipt.source_draft.is_some(), refused);
        assert_eq!(transport.writes_to("email-old"), ["destroy"]);
        let named = format!("keywords/{}", accepted_marker(Some("new-submission")));
        let marked = transport
            .writes_to("email-created")
            .iter()
            .any(|write| write[&named] == true);
        assert_eq!(marked, refused);
    }
}

/// With the draft gone nothing tells an old copy linked to its id from the send
/// itself. The receipt names the one imported last.
#[tokio::test]
async fn a_replay_without_its_draft_reports_the_newest_send() {
    for newest in ["email-staged", "email-created"] {
        let mut transport = declining_transport();
        transport.submission_query_total = true;
        transport.stagings = vec!["email-staged".into(), "email-created".into()];
        let draft = serde_json::json!("email-old");
        transport.destroyed.lock().unwrap().push(draft);
        for (id, message) in [
            ("email-staged", STORED_DRAFT),
            ("email-created", ANOTHER_MESSAGE),
        ] {
            let row = keyword_row([link_to("email-old"), marker_for(message, None)]);
            transport.keyword_rows.insert(id, row);
            let at = if id == newest {
                "2026-01-02T00:00:00Z"
            } else {
                "2025-01-02T00:00:00Z"
            };
            transport.received.insert(id, at);
        }
        let receipt = draft_send_against(&transport).await.expect("reported");
        assert_eq!(receipt.id, message_ref(newest));
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

/// The payload of a schedule names its draft by an id that is another message's
/// here. That one is nobody's to retire, and no draft is left behind the
/// payload: a cancel gives it back, claimed or not, and a sent one goes.
#[tokio::test]
async fn a_payload_never_retires_another_message_under_its_drafts_id() {
    use bifrost_types::DraftRestoration;
    for refused in [false, true] {
        for (name, mut transport) in payloads_beside_their_draft() {
            transport.messages.insert("source-draft", ANOTHER_MESSAGE);
            transport.claims_refused = refused;
            assert_eq!(
                cancel_held_against(&transport).await.unwrap().unwrap(),
                DraftRestoration::Restored,
                "{name}, {refused}"
            );
            assert!(transport.writes_to("source-draft").is_empty(), "{name}");
        }
    }
    let mut transport = held_cancel_transport();
    transport.held_links = source_links();
    transport.stagings = vec!["email-old".into()];
    transport.held_statuses = vec!["final"];
    transport.messages.insert("source-draft", ANOTHER_MESSAGE);
    sweep_held(&transport, &mut 0).await;
    assert!(transport.writes_to("source-draft").is_empty());
    assert_eq!(transport.writes_to("email-old"), ["destroy"]);
}

async fn sweep_held(transport: &SendTransport, position: &mut u64) {
    sweep_schedules(transport, super::schedule_claim::Kind::Held, position).await;
}

async fn sweep_filed(transport: &SendTransport) {
    sweep_schedules(transport, super::schedule_claim::Kind::Filed, &mut 0).await;
}

async fn sweep_schedules(
    transport: &SendTransport,
    kind: super::schedule_claim::Kind,
    position: &mut u64,
) {
    let owner = send_account(transport.clone())
        .view::<crate::core::capability::Submission>()
        .unwrap();
    let _ = super::schedule_claim::sweep(
        &owner,
        kind,
        position,
        super::schedule_claim::Extent::Window,
    )
    .await;
}

/// The sweep retires the draft behind a payload before it removes the
/// payload, and does either only once the send went out. An import whose
/// submission never landed says nothing about its draft.
#[tokio::test]
async fn the_sweep_retires_a_payloads_draft_first_and_only_after_the_send() {
    for (statuses, refused, draft, payload) in [
        (vec!["final"], vec![], 1, 1),
        // Refused, so the payload stays as the proof of the send.
        (vec!["final"], vec!["source-draft"], 1, 0),
        (vec!["pending"], vec![], 0, 0),
        (vec![], vec![], 0, 0),
    ] {
        let mut transport = declining_transport();
        transport.held_message_id = Some("held@example.test");
        transport.held_links = source_links();
        transport.strict_state = Some(Arc::default());
        transport.stagings = vec!["email-old".into()];
        transport.held_statuses = statuses.clone();
        transport.write_refused = refused.clone();
        sweep_held(&transport, &mut 0).await;
        assert_eq!(
            transport.writes_to("source-draft").len(),
            draft,
            "{statuses:?}"
        );
        assert_eq!(
            transport.writes_to("email-old").len(),
            payload,
            "{statuses:?}"
        );
        if payload == 1 {
            let order = transport.calls("Email/set");
            assert_eq!(order[0]["destroy"], serde_json::json!(["source-draft"]));
        }
    }
}

/// A resolved hold that is also filed elsewhere stays there, out of Drafts
/// and free of its hold.
#[tokio::test]
async fn the_sweep_keeps_a_resolved_hold_in_its_other_mailboxes() {
    let mut transport = declining_transport();
    transport.held_message_id = Some("held@example.test");
    transport.stagings = vec!["email-old".into()];
    transport.held_statuses = vec!["final"];
    transport.placements.insert(
        "email-old",
        serde_json::json!({"projects": true, "drafts": true}),
    );
    sweep_held(&transport, &mut 0).await;
    let mut expected = unfiled(true);
    for keyword in super::held_send::hold_keywords(
        "held@example.test",
        &crate::mailbox::MailboxId::new("drafts"),
    ) {
        expected[format!("keywords/{}", keyword.as_str())] = serde_json::Value::Null;
    }
    assert_eq!(transport.writes_to("email-old"), [expected]);
}

/// What cancelling, or a refused replacement, leaves of a payload and of the
/// draft it was sent in place of.
fn assert_one_draft(transport: &SendTransport, name: &str) {
    assert_eq!(transport.writes_to("source-draft"), ["destroy"], "{name}");
    let restored = transport.writes_to("email-old").pop().expect("a restore");
    assert_eq!(restored["keywords/$draft"], true, "{name}");
    for link in source_links() {
        assert_eq!(
            restored.get(format!("keywords/{link}")),
            Some(&serde_json::Value::Null),
            "{name}: a returned draft keeps no link"
        );
    }
    let retired = transport
        .calls("Email/set")
        .iter()
        .position(|call| call["destroy"].is_array())
        .unwrap();
    assert_eq!(retired + 2, transport.calls("Email/set").len(), "{name}");
    assert!(markers_of(transport).is_empty(), "{name}");
}

/// The held and the filed payload of a draft whose retirement failed when it
/// was sent.
fn payloads_beside_their_draft() -> [(&'static str, SendTransport); 2] {
    let mut held = held_cancel_transport();
    held.held_links = source_links();
    let mut filed = filed_transport();
    filed.keyword_rows.insert(
        "email-old",
        serde_json::json!({
            "$seen": true,
            (source_links()[0].as_str()): true,
            (source_links()[1].as_str()): true,
        }),
    );
    [("held", held), ("filed", filed)].map(|(name, mut transport)| {
        transport.strict_state = Some(Arc::default());
        transport
            .placements
            .insert("source-draft", serde_json::json!({"drafts": true}));
        (name, transport)
    })
}

/// Cancelling a schedule returns one draft of the message, whichever kind it
/// is: the draft behind the payload is retired first. When it cannot be, the
/// payload stays claimed as withdrawn, and the sweep finishes later.
#[tokio::test]
async fn cancelling_a_payload_never_leaves_two_drafts() {
    use bifrost_types::DraftRestoration;
    for (name, transport) in payloads_beside_their_draft() {
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            DraftRestoration::Restored,
            "{name}"
        );
        assert_one_draft(&transport, name);
    }
    for (name, mut transport) in payloads_beside_their_draft() {
        transport.write_refused = vec!["source-draft"];
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            DraftRestoration::Unconfirmed,
            "{name}"
        );
        assert_withdrawn(&transport, name);

        // The original submission is not asked about again: the server may
        // have purged it.
        transport.write_refused.clear();
        transport.requests.lock().unwrap().clear();
        transport.stagings = vec!["email-old".into()];
        transport.submission_get = Some((serde_json::json!([]), serde_json::json!([])));
        sweep_held(&transport, &mut 0).await;
        sweep_filed(&transport).await;
        assert_one_draft(&transport, name);
    }
}

/// A payload whose withdrawal is recorded and whose restore is outstanding.
fn assert_withdrawn(transport: &SendTransport, name: &str) {
    let markers = markers_of(transport);
    assert!(
        markers
            .iter()
            .any(|marker| marker.starts_with("$bifrost-withdrawn-")),
        "{name}: {markers:?}"
    );
    assert!(
        transport
            .writes_to("email-old")
            .iter()
            .all(|write| write.get("keywords/$draft").is_none()),
        "{name}"
    );
}

/// A refused replacement ends like a cancel does.
#[tokio::test]
async fn a_refused_reschedule_never_leaves_two_drafts() {
    for (name, mut transport) in payloads_beside_their_draft() {
        transport.fail_submission = true;
        reschedule_against(&transport)
            .await
            .expect_err("the replacement was refused");
        assert_one_draft(&transport, name);
    }
    for (name, mut transport) in payloads_beside_their_draft() {
        transport.fail_submission = true;
        transport.write_refused = vec!["source-draft"];
        reschedule_against(&transport)
            .await
            .expect_err("the replacement was refused");
        assert_withdrawn(&transport, name);
    }
}

/// A draft the user has moved out of Drafts and unflagged is still marked
/// sent, so a stale flag write cannot make it sendable again once its payload
/// is gone.
#[tokio::test]
async fn a_draft_moved_elsewhere_is_still_retired() {
    let mut transport = held_cancel_transport();
    transport.held_links = source_links();
    transport.stagings = vec!["email-old".into()];
    transport.held_statuses = vec!["final"];
    transport
        .placements
        .insert("source-draft", serde_json::json!({"projects": true}));
    transport
        .keyword_rows
        .insert("source-draft", serde_json::json!({"$seen": true}));
    sweep_held(&transport, &mut 0).await;
    assert_eq!(transport.writes_to("source-draft"), [unfiled(false)]);
    assert_eq!(transport.writes_to("email-old"), ["destroy"]);
}

/// A link that proves no draft retires none, and does not hold the message
/// up either: an ordinary draft is what the user gets back.
#[tokio::test]
async fn an_unproven_link_retires_no_draft_and_strands_nothing() {
    for links in [
        vec![source_links().remove(0)],
        [source_links(), links_for("other-draft")].concat(),
    ] {
        let mut transport = held_cancel_transport();
        transport.held_links = links.clone();
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            bifrost_types::DraftRestoration::Restored
        );
        assert!(transport.writes_to("source-draft").is_empty());
        assert!(transport.writes_to("other-draft").is_empty());
        let restored = transport.writes_to("email-old").pop().unwrap();
        for link in links {
            assert!(restored.get(format!("keywords/{link}")).is_some());
        }
    }
}

/// A sent payload whose link proves no draft is kept: the link is what stops
/// a draft left beside it from being sent again.
#[tokio::test]
async fn a_sent_payload_of_an_unproven_draft_is_kept_as_evidence() {
    let mut transport = held_cancel_transport();
    transport.held_links = vec![source_links().remove(0)];
    transport.stagings = vec!["email-old".into()];
    transport.held_statuses = vec!["final"];
    sweep_held(&transport, &mut 0).await;
    assert!(transport.calls("Email/set").is_empty());
}

/// Feed the actual immediate import, without its failed Sent patch, to
/// a second device cancelling while the submission is still pending.
#[tokio::test]
async fn cancelling_an_immediate_restamp_returns_the_unfiled_copy() {
    let mut sender = declining_transport();
    sender.implicit_answer = "refused";
    draft_send_at(
        crate::sync::registry::Slot::from_test(send_account(sender.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("source-draft")),
        None,
        None,
        Some(pressed_send()),
        0,
    )
    .await
    .unwrap();
    assert_eq!(sender.writes_to("source-draft"), ["destroy"]);
    let submit = sender.calls("EmailSubmission/set").remove(0);
    let patch = &submit["onSuccessUpdateEmail"]["#submit0"];
    assert_eq!(patch["mailboxIds/sent"], true);
    assert!(patch.get("keywords/$draft").is_none());

    let mut transport = filed_transport();
    transport.strict_state = Some(Arc::default());
    transport
        .placements
        .insert("email-old", serde_json::json!({"drafts": true}));
    transport
        .keyword_rows
        .insert("email-old", staged_keywords(&sender).remove(0));
    transport
        .destroyed
        .lock()
        .unwrap()
        .push("source-draft".into());
    assert_eq!(
        cancel_held_against(&transport).await.unwrap().unwrap(),
        bifrost_types::DraftRestoration::Restored
    );
    let restored = transport.writes_to("email-old").pop().unwrap();
    assert_eq!(restored["keywords/$draft"], true);
    assert!(transport.writes_to("source-draft").is_empty());
}

/// A payload whose move to Sent failed waits in Drafts without `$draft`. It
/// is the only copy left once its draft is retired, so a cancel returns it
/// too. Neither a legacy link alone nor another client's Email there
/// names a source that a cancel can retire.
#[tokio::test]
async fn a_cancel_returns_a_payload_that_never_reached_sent() {
    let unnamed = vec![source_links().remove(0), placeholder()];
    for links in [source_links(), unnamed, Vec::new()] {
        let ours = links == source_links();
        let expected = if ours {
            bifrost_types::DraftRestoration::Restored
        } else {
            bifrost_types::DraftRestoration::NotAttempted
        };
        let [_, (_, mut transport)] = payloads_beside_their_draft();
        transport
            .placements
            .insert("email-old", serde_json::json!({"drafts": true}));
        let keywords: serde_json::Map<_, _> =
            links.into_iter().map(|link| (link, true.into())).collect();
        transport.keyword_rows.insert("email-old", keywords.into());
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            expected
        );
        let last = transport.writes_to("email-old").pop().unwrap();
        assert_eq!(last["keywords/$draft"] == true, ours);
        assert!(last.get("mailboxIds/sent").is_none());
    }
}

/// A server that will not take the claim leaves a reschedule's schedule as it
/// was. A cancel still stops the send, and returns the message only when the
/// draft behind it is gone before the cancel: once the row is canceled, a
/// repeated send of that draft could put the message out again.
#[tokio::test]
async fn a_refused_claim_never_strands_a_withdrawn_message() {
    for (name, mut transport) in payloads_beside_their_draft() {
        transport.claims_refused = true;
        let error = reschedule_against(&transport)
            .await
            .expect_err("the claim was refused");
        assert!(error.partial_commit().is_none(), "{name}");
        assert!(transport.calls("EmailSubmission/set").is_empty(), "{name}");

        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            bifrost_types::DraftRestoration::Restored,
            "{name}"
        );
        assert_eq!(transport.writes_to("source-draft"), ["destroy"], "{name}");
        let requests = transport.requests.lock().unwrap().clone();
        let at = |wanted: &dyn Fn(&serde_json::Value) -> bool| {
            requests
                .iter()
                .position(|calls| calls.iter().any(wanted))
                .unwrap()
        };
        assert!(
            at(&|call| call[1]["destroy"].is_array())
                < at(&|call| call[0] == "EmailSubmission/set"),
            "{name}"
        );
    }
    for (name, mut transport) in payloads_beside_their_draft() {
        transport.claims_refused = true;
        transport.write_refused = vec!["source-draft"];
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            bifrost_types::DraftRestoration::Unconfirmed,
            "{name}"
        );
        assert_eq!(transport.calls("EmailSubmission/set").len(), 1, "{name}");
        assert!(
            transport
                .writes_to("email-old")
                .iter()
                .all(|write| write.get("keywords/$draft").is_none()),
            "{name}"
        );
    }
}

fn refused_held_replacement() -> SendTransport {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.held_message_id = Some("held@example.test");
    transport.held_links = source_links();
    transport.strict_state = Some(Arc::default());
    transport
}

/// Retiring the draft moves the Email state, so everything is read again: a
/// submission that appeared meanwhile keeps the payload for its schedule.
#[tokio::test]
async fn a_restore_rechecks_for_a_rival_after_retiring_the_source() {
    let mut transport = refused_held_replacement();
    transport.cleanup_rival = true;
    reschedule_against(&transport)
        .await
        .expect_err("replacement refused");
    assert_eq!(transport.writes_to("source-draft"), ["destroy"]);
    assert!(
        transport
            .writes_to("email-old")
            .iter()
            .all(|write| write.get("keywords/$draft").is_none())
    );
    assert!(markers_of(&transport).is_empty(), "an ordinary hold again");
}

#[tokio::test]
async fn a_restore_has_three_guarded_attempts_after_retirement() {
    let transport = refused_held_replacement();
    transport
        .restore_mismatches
        .store(2, std::sync::atomic::Ordering::Relaxed);
    reschedule_against(&transport)
        .await
        .expect_err("replacement refused");
    assert_eq!(transport.writes_to("source-draft"), ["destroy"]);
    assert_eq!(held_restore_patch(&transport)["keywords/$draft"], true);
    assert!(markers_of(&transport).is_empty());
}

async fn send_with_implicit_answer(
    answer: &'static str,
    save_to_sent: Option<bool>,
) -> bifrost_types::SendReceipt {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-send");
    transport.implicit_answer = answer;
    let mut request = basic_send_request();
    request.save_to_sent = save_to_sent;
    send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        None,
        request,
    )
    .await
    .expect("a committed submission is Ok whatever the implicit Email/set says")
}

#[tokio::test]
async fn send_reports_the_implicit_sent_move_per_item() {
    use bifrost_types::{SentCopy, SentCopyNotFiled};
    assert!(matches!(
        send_with_implicit_answer("refused", None).await.sent_copy,
        SentCopy::NotFiled {
            reason: SentCopyNotFiled::MoveRefused,
            detail: Some(_)
        }
    ));
    assert!(matches!(
        send_with_implicit_answer("method", None).await.sent_copy,
        SentCopy::NotFiled {
            reason: SentCopyNotFiled::MoveRefused,
            detail: Some(_)
        }
    ));
    assert!(matches!(
        send_with_implicit_answer("unanswered", None)
            .await
            .sent_copy,
        SentCopy::Uncertain { .. }
    ));
    // No implicit response at all, though RFC 8621 s7.5 requires one.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_answer = "applied";
    let receipt = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        None,
        basic_send_request(),
    )
    .await
    .expect("submission succeeds");
    assert!(matches!(receipt.sent_copy, SentCopy::Uncertain { .. }));
}

/// Every refused or unconfirmed implicit step names the surviving Email by
/// its owner-qualified message id; an applied step or an explicit
/// `notFound` names nothing.
#[tokio::test]
async fn a_send_names_its_email_when_the_implicit_step_did_not_confirm() {
    for (answer, save_to_sent, expected) in [
        ("applied", None, None),
        ("notfound", None, None),
        (
            "refused",
            None,
            Some((StagingAction::FileToSent, StagingOutcome::Refused)),
        ),
        (
            "method",
            None,
            Some((StagingAction::FileToSent, StagingOutcome::Refused)),
        ),
        (
            "unanswered",
            None,
            Some((StagingAction::FileToSent, StagingOutcome::Unconfirmed)),
        ),
    ] {
        let receipt = send_with_implicit_answer(answer, save_to_sent).await;
        let got = receipt
            .staging
            .as_ref()
            .map(|staging| (staging.action, staging.outcome));
        assert_eq!(got, expected, "{answer} {save_to_sent:?}");
        if let Some(staging) = receipt.staging {
            assert_eq!(
                staging.email,
                Some(bifrost_types::ObjectId(pq("email-created")))
            );
        }
    }
}

/// A send that declined its Sent copy goes out held, by either door, and its
/// Email is removed only once the send is final. While the server may still
/// stop it the Email stays, so a cancel has a message to give back. No record
/// under the very state the create produced is a relay that keeps none.
#[tokio::test]
async fn a_declined_email_is_removed_only_once_its_send_is_final() {
    for raw in [false, true] {
        for (status, removed, outcome) in [
            ("final", true, None),
            ("unstored", true, None),
            // The hold names the submission, so a cancel of it anywhere gives
            // the message back.
            ("pending", false, Some(StagingOutcome::Held)),
            ("canceled", false, Some(StagingOutcome::Held)),
        ] {
            let mut transport = SendTransport::new(false, false, false, false);
            transport.accepted_status = status;
            transport.strict_state = Some(Arc::default());
            let owner = crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            )
            .view::<crate::core::capability::Submission>()
            .unwrap();
            let receipt = if raw {
                // No Message-ID for the hold to bind.
                send_raw_message(owner, Bytes::from_static(RAW_SELF), Some(false)).await
            } else {
                let mut request = basic_send_request();
                request.save_to_sent = Some(false);
                send_message(owner, 3600, None, request).await
            }
            .expect("accepted");
            assert!(matches!(
                receipt.sent_copy,
                bifrost_types::SentCopy::NotRequested
            ));
            let submission = &transport.calls("EmailSubmission/set")[0];
            assert!(submission.get("onSuccessDestroyEmail").is_none());
            assert!(submission.get("onSuccessUpdateEmail").is_none());
            let written = transport.created_email().unwrap()["keywords"].clone();
            assert_eq!(written[super::held_send::HOLD_KEYWORD], true);
            assert!(written.get("$draft").is_none());
            let writes = transport.writes_to("email-created");
            // The double moves the Email state after an import, so a reschedule
            // could have replaced the canceled submission.
            assert_eq!(
                writes.len(),
                usize::from(status != "canceled" || !raw),
                "raw {raw}, {status}"
            );
            if removed {
                assert_eq!(writes, ["destroy"]);
            } else if let [write] = &writes[..] {
                let super::held_send::Carrier::Named(hint) = carried_by("new-submission") else {
                    unreachable!()
                };
                assert!(
                    write
                        .as_object()
                        .unwrap()
                        .iter()
                        .any(|(path, on)| path.ends_with(&hint) && on == true),
                    "raw {raw}: {write}"
                );
            }
            assert_eq!(
                receipt.id,
                if removed {
                    correlation_ref("email-created")
                } else {
                    message_ref("email-created")
                }
            );
            assert_eq!(
                leftover(receipt.staging.as_ref()),
                outcome.map(|outcome| (pq("email-created"), outcome))
            );
            if let Some(staging) = receipt.staging {
                assert_eq!(
                    staging.detail.message.as_str().contains("cancelled"),
                    status == "canceled"
                );
            }
        }
    }
}

const RAW_SELF: &[u8] = b"From: identity@example.test\r\nTo: rcpt@example.test\r\n\r\nbody\r\n";

/// A server that repaired a raw import answers another blob, and the hold does
/// not verify. The door knows the Email and holds it under its id, so a cancel
/// or the sweep can return it.
#[tokio::test]
async fn a_repaired_raw_import_is_held_under_its_id() {
    for status in ["pending", "canceled"] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.accepted_status = status;
        transport.repaired_blob = Some("blob-repaired");
        transport.created_read_state = Some("email-imported-state");
        send_raw_message(
            send_account(transport.clone()).view().unwrap(),
            Bytes::from_static(RAW_SELF),
            Some(false),
        )
        .await
        .expect("accepted");
        let writes = transport.writes_to("email-created");
        let [write] = &writes[..] else {
            panic!("{status}: {writes:?}");
        };
        let hint = super::schedule_claim::submission_hint(
            &crate::email_submission::EmailSubmissionId::new("new-submission"),
        );
        assert!(
            write
                .as_object()
                .unwrap()
                .iter()
                .any(|(path, on)| path.starts_with("keywords/$bifrost-hold-")
                    && path.ends_with(&hint)
                    && on == true),
            "{status}: {write}"
        );
        // Read back, the hold verifies against the Email the server keeps.
        transport
            .placements
            .insert("email-created", serde_json::json!({"drafts": true}));
        let mail = send_account(transport.clone());
        let seen = super::schedule_claim::read(&mail, &EmailId::new("email-created"))
            .await
            .unwrap()
            .unwrap();
        assert!(seen.hold.is_some(), "{status}");
    }
}

/// A plain cancel leaves the draft behind a payload unprotected until it
/// claims the payload. If anything was submitted in between, the draft may
/// have gone out again, and the payload does not come back as a second one.
#[tokio::test]
async fn a_plainly_cancelled_payload_stays_once_something_was_submitted_since() {
    for (submitted_since, draft_left, being_sent, id_reused) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        // Another message has the id of the draft, which is gone then.
        (false, false, false, true),
    ] {
        let stays = submitted_since || draft_left || being_sent;
        let [_, (_, mut transport)] = payloads_beside_their_draft();
        transport.row_statuses = Arc::new(std::sync::Mutex::new(["unreadable", "pending"].into()));
        transport.submitted_since = submitted_since;
        if id_reused {
            transport.messages.insert("source-draft", ANOTHER_MESSAGE);
        } else if !draft_left {
            let retired = serde_json::json!("source-draft");
            transport.destroyed.lock().unwrap().push(retired);
        }
        transport.stagings = vec!["email-old".into()];
        if being_sent {
            transport.stagings.push("email-staged".into());
        }
        let receipt = cancel_scheduled_send(
            send_account(transport.clone()).view().unwrap(),
            bifrost_types::ScheduledSendHandle(pq("old-submission")),
        )
        .await
        .expect("stopped");
        assert_eq!(
            receipt,
            bifrost_types::CancelSendReceipt::Withdrawn(if stays {
                bifrost_types::DraftRestoration::Unconfirmed
            } else {
                bifrost_types::DraftRestoration::Restored
            })
        );
        assert_eq!(transport.calls("Email/set").is_empty(), stays);
    }
}

/// A send another client rescheduled meanwhile, or is rescheduling, still goes
/// out, and is not reported as cancelled.
#[tokio::test]
async fn a_rescheduled_send_is_not_reported_as_cancelled() {
    for (claimed, live) in [(false, false), (false, true), (true, false)] {
        let replaced = claimed || live;
        let mut transport = SendTransport::new(false, false, false, false);
        transport.accepted_status = "canceled";
        if live {
            transport.submission_query_ids = vec!["replacement"];
        }
        if claimed {
            transport.held_markers.lock().unwrap().insert(
                "email-created".into(),
                ["$bifrost-dispatching-0000000000000001".into()].into(),
            );
            transport.patched.lock().unwrap().insert(
                "email-created".into(),
                [("$bifrost-dispatching-0000000000000001".into(), true)].into(),
            );
        }
        let mut request = basic_send_request();
        request.save_to_sent = Some(false);
        let receipt = send_message(
            send_account(transport.clone()).view().unwrap(),
            0,
            None,
            request,
        )
        .await
        .expect("accepted");
        let staging = receipt.staging.expect("the Email stays");
        assert_eq!(staging.outcome, StagingOutcome::Held);
        assert_eq!(
            staging.detail.message.as_str().contains("cancelled"),
            !replaced
        );
    }
}

/// A final send whose Email a cancel or another submission needs is left,
/// whatever the status said.
#[tokio::test]
async fn a_final_send_never_removes_an_email_something_else_needs() {
    // Another submission waits in the queue, whatever a query calls it.
    let mut waiting = declining_transport();
    waiting.held_statuses = vec!["final", "queued"];

    let mut transport = declining_transport();
    transport.keyword_rows.insert(
        "email-old",
        serde_json::json!({
            "$draft": true, "$bifrost-dispatching-0000000000000001": true,
            "$bifrost-rescheduling": true,
        }),
    );
    for (transport, held) in [(waiting, true), (transport, false)] {
        let left = super::declined::Accepted {
            mail: &send_account(transport.clone()),
            owner: &send_account(transport.clone()).view().unwrap(),
            email: &EmailId::new("email-old"),
            drafts: &crate::mailbox::MailboxId::new("drafts"),
            submission: None,
            own: true,
            status: Some(crate::email_submission::UndoStatus::Final),
            created_at: None,
            may_be_unheld: true,
            held_at: None,
        }
        .settle()
        .await;
        assert_eq!(
            matches!(left, super::declined::Disposed::Held),
            held,
            "{left:?}"
        );
        assert!(transport.calls("Email/set").is_empty());
    }
}

/// The hold a stored draft gets from its submission names no carrier, since
/// a canceled submission of an earlier send may name the same Email. The door
/// adds it once it reads its own submission pending, or canceled with nothing
/// having touched the Email since the draft was read.
#[tokio::test]
async fn a_stored_drafts_hold_is_bound_to_its_submission() {
    let carrier = super::held_send::Carrier::named(
        &crate::email_submission::EmailSubmissionId::new("new-submission"),
    );
    for (status, moved, bound) in [
        ("pending", false, true),
        ("pending", true, true),
        ("canceled", false, true),
        ("canceled", true, false),
    ] {
        let mut transport = declining_transport();
        transport.accepted_status = status;
        // The state the double reads every Email at.
        transport.implicit_email_state = Some("email-state");
        transport.implicit_old_state = Some(if moved { "elsewhere" } else { "email-state" });
        draft_send_declined(&transport, true, None)
            .await
            .expect("scheduled");
        let writes = transport.writes_to("email-old");
        assert_eq!(writes.len(), usize::from(bound), "{status}, moved {moved}");
        if bound {
            let write = writes[0].as_object().unwrap();
            assert_eq!(write.len(), 2, "one digest keyword for another");
            let (mark, _) = write.iter().find(|(_, on)| **on == true).unwrap();
            let super::held_send::Carrier::Named(hint) = &carrier else {
                unreachable!()
            };
            assert!(mark.ends_with(hint.as_str()), "{mark}");
        }
    }
}

#[tokio::test]
async fn raw_and_draft_sends_report_a_refused_sent_move() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-raw-send");
    transport.implicit_answer = "refused";
    let raw = send_raw_message(
        (crate::sync::registry::Slot::from_test(send_account(transport), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        Bytes::from_static(b"raw message"),
        None,
    )
    .await
    .expect("submission succeeds");
    assert!(matches!(
        raw.sent_copy,
        bifrost_types::SentCopy::NotFiled {
            reason: bifrost_types::SentCopyNotFiled::MoveRefused,
            ..
        }
    ));
    let staging = raw.staging.expect("the imported Email is named");
    assert_eq!(
        staging.email,
        Some(bifrost_types::ObjectId(pq("email-created")))
    );
    assert_eq!(staging.action, bifrost_types::StagingAction::FileToSent);

    // A scheduled draft send carries the schedule handle as its id, so the
    // staging record is the only place the submitted draft is named.
    for scheduled in [
        None,
        Some(std::time::SystemTime::now() + std::time::Duration::from_secs(600)),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.implicit_email_state = Some("email-after-draft-send");
        transport.implicit_answer = "refused";
        let draft = draft_send(
            (crate::sync::registry::Slot::from_test(send_account(transport), send_state_map()))
                .view::<crate::core::capability::Submission>()
                .unwrap(),
            bifrost_types::DraftHandle(pq("email-old")),
            None,
            scheduled,
            3600,
        )
        .await
        .expect("submission succeeds");
        assert!(matches!(
            draft.sent_copy,
            bifrost_types::SentCopy::NotFiled {
                reason: bifrost_types::SentCopyNotFiled::MoveRefused,
                ..
            }
        ));
        assert_eq!(
            matches!(draft.id, bifrost_types::SubmissionRef::Scheduled(_)),
            scheduled.is_some()
        );
        let staging = draft.staging.expect("the submitted draft is named");
        assert_eq!(
            staging.email,
            Some(bifrost_types::ObjectId(pq("email-old")))
        );
        assert_eq!(staging.outcome, bifrost_types::StagingOutcome::Refused);
    }
}

#[tokio::test]
async fn separate_submission_account_routes_receipts_and_drafts() {
    use bifrost_types::{DraftHandle, SentCopy, SubmissionRef};

    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-send");
    let primary = send_account(transport.clone());
    let submission = crate::account::Account::new(primary.client().clone(), "shared");
    let mut registry = crate::sync::registry::Registry::new(primary);
    registry.install_submission(submission);
    let submission = registry.families.submission.clone().unwrap();
    let mail = submission.view::<crate::core::capability::Mail>().unwrap();

    let created = draft_create(mail.clone(), bifrost_types::DraftPatch::default())
        .await
        .unwrap();
    let draft = created.id().unwrap().clone();
    let saved = draft_update(
        mail.clone(),
        Some(submission.clone()),
        draft.clone(),
        bifrost_types::DraftPatch::default().into(),
    )
    .await
    .unwrap();
    assert_eq!(saved.draft.id(), Some(&draft));
    let expected = super::super::foreign::encode_object("shared", "email-created");
    let ordinary = send_message(submission.clone(), 0, None, basic_send_request())
        .await
        .unwrap();
    let SubmissionRef::Message(id) = ordinary.id.clone() else {
        panic!("the receipt should name an Email");
    };
    let raw = send_raw_message(submission.clone(), Bytes::from_static(b"raw message"), None)
        .await
        .unwrap();
    // One id stands for a new Email from here on, and again below.
    transport.patched.lock().unwrap().clear();
    let from_draft = draft_send(submission.clone(), draft.clone(), None, None, 0)
        .await
        .unwrap();
    for receipt in [ordinary, raw, from_draft] {
        assert_eq!(receipt.id, message_ref(&expected));
        assert!(matches!(
            receipt.sent_copy,
            SentCopy::Filed { id: Some(id) } if id.0 == expected
        ));
    }
    assert_eq!(draft, DraftHandle(expected));
    assert_eq!(
        registry.object(&draft.0).map(|slot| slot.id_str()),
        Some("shared")
    );
    // An unqualified id names no account at all, not the primary's.
    assert!(registry.object("email-created").is_none());
    assert_eq!(registry.shared().count(), 0);

    let before = transport.calls("Email/set").len();
    let wrong = super::super::foreign::encode_object("other", "email-created");
    assert!(
        draft_discard(mail.clone(), Some(submission.clone()), DraftHandle(wrong))
            .await
            .is_err()
    );
    assert_eq!(transport.calls("Email/set").len(), before);
    transport.patched.lock().unwrap().clear();
    draft_discard(mail, Some(submission.clone()), draft)
        .await
        .unwrap();
    let destroy = transport.calls("Email/set").last().unwrap().clone();
    assert_eq!(destroy["destroy"], serde_json::json!(["email-created"]));
    // Guarded by the state of the read that proved it a draft.
    assert!(destroy["ifInState"].is_string(), "{destroy}");

    let mut scheduled = basic_send_request();
    scheduled.scheduled =
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
    let SubmissionRef::Scheduled(handle) =
        send_message(submission.clone(), usize::MAX, None, scheduled)
            .await
            .unwrap()
            .id
    else {
        panic!("the receipt should name a scheduled submission");
    };
    assert_eq!(
        handle.0,
        super::super::foreign::encode_object("shared", "new-submission")
    );
    let original = bifrost_types::ScheduledSendHandle(super::super::foreign::encode_object(
        "shared",
        "old-submission",
    ));
    let replacement = reschedule_send(
        submission.clone(),
        usize::MAX,
        original,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_900),
    )
    .await
    .unwrap();
    assert_eq!(replacement, handle);
    cancel_scheduled_send(submission, replacement)
        .await
        .unwrap();
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(
        sets.last().unwrap()["update"]["new-submission"]["undoStatus"],
        "canceled"
    );

    let read = crate::sync::hydrate::stream(
        Arc::new(registry),
        Box::pin(futures::stream::iter([id, ObjectId(pq("email-created"))])),
        bifrost_types::Projection::FlagsOnly,
    );
    let _events = read.collect::<Vec<_>>().await;
    let gets = transport.calls("Email/get");
    for (get, account) in gets[gets.len() - 2..].iter().zip(["primary", "shared"]) {
        assert_eq!(get["accountId"], account);
        assert_eq!(get["ids"], serde_json::json!(["email-created"]));
    }
}

/// A send whose From is the shared mailbox's `identity-primary` address,
/// which selects that identity among the mailbox's two.
fn foreign_send_request() -> bifrost_types::SendRequest {
    let mut request = basic_send_request();
    request.from = Some(bifrost_types::Address::bare("identity@example.test"));
    request
}

fn foreign_slot(transport: &SendTransport) -> SubmissionAccount {
    let primary = send_account(transport.clone());
    let shared: MailAccount = crate::sync::registry::Slot::new(primary.client().clone(), "shared");
    crate::sync::registry::Slot::from_test(shared, send_state_map())
        .view::<crate::core::capability::Submission>()
        .unwrap()
}

#[tokio::test]
async fn ambiguous_send_as_is_refused_before_any_write() {
    // Send As overrides an uncovered From with the mailbox's default; a
    // mailbox holding two identities has none, so the send is refused
    // rather than going out under whichever the server listed first.
    let transport = SendTransport::new(false, false, false, false);
    let error = send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::As(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: None,
            hints: Vec::new(),
        }),
        basic_send_request(),
    )
    .await
    .expect_err("an uncovered send-as From is refused");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentitySelection)
    );
    assert_eq!(transport.method_sequence(), ["Identity/get"]);
}

#[tokio::test]
async fn on_behalf_of_send_submits_the_identity_covering_its_author() {
    // The mailbox holds two identities; the consumer's From selects the one
    // that covers it, stays the author, and the delegate becomes Sender.
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = Some(bifrost_types::Address::bare("selected@example.test"));
    send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId("shared".into())),
            self_address: Some(bifrost_types::Address::bare("delegate@example.test")),
            personal: None,
            hints: Vec::new(),
        }),
        request,
    )
    .await
    .expect("on-behalf-of submission succeeds");
    let email = &transport.calls("Email/set")[0]["create"];
    let email = email.as_object().unwrap().values().next().unwrap();
    assert_eq!(email["from"][0]["email"], "selected@example.test");
    assert_eq!(email["sender"][0]["email"], "delegate@example.test");
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(submit["identityId"], "identity-selected");
    assert_eq!(
        submit["envelope"]["mailFrom"]["email"],
        "selected@example.test"
    );
}

#[tokio::test]
async fn on_behalf_of_without_a_discovered_address_names_the_personal_mailbox() {
    // Bearer credentials, no Principals, an opaque login: the delegate is
    // the one mailbox the personal account's identities name, spelled as
    // the server lists it, and the shared author and envelope are untouched.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.identity_rows = Some(serde_json::json!([
        {"id": "identity-primary", "name": "Dee Legate", "email": "Dee.Legate@example.test"},
    ]));
    let mut request = basic_send_request();
    request.from = Some(bifrost_types::Address::bare("shared@example.test"));
    send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: Some(raw_send_slot(&transport)),
            hints: vec!["opaque-login".into()],
        }),
        request,
    )
    .await
    .expect("on-behalf-of submission succeeds");
    let email = &transport.calls("Email/set")[0]["create"];
    let email = email.as_object().unwrap().values().next().unwrap();
    assert_eq!(email["from"][0]["email"], "shared@example.test");
    assert_eq!(email["sender"][0]["email"], "Dee.Legate@example.test");
    assert_eq!(email["sender"][0]["name"], "Dee Legate");
    let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
    assert_eq!(
        submit["envelope"]["mailFrom"]["email"],
        "shared@example.test"
    );
    let gets = transport.calls("Identity/get");
    assert_eq!(gets[0]["accountId"], "primary");
    assert_eq!(gets[1]["accountId"], "shared");
}

/// BITES the refusal order: an on-behalf-of send selecting an identity that
/// is not the shared mailbox's is refused before the personal delegate
/// lookup, whose read would otherwise run first and could mask the refusal.
#[tokio::test]
async fn on_behalf_of_refuses_another_accounts_identity_before_the_delegate_lookup() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = Some(bifrost_types::Address::bare("shared@example.test"));
    request.identity = Some(bifrost_types::IdentityId(pq("identity-primary")));
    let error = send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: Some(raw_send_slot(&transport)),
            hints: vec!["opaque-login".into()],
        }),
        request,
    )
    .await
    .expect_err("the primary's identity is not the shared mailbox's");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentitySelection)
    );
    assert!(
        transport.method_sequence().is_empty(),
        "nothing is read first"
    );
}

#[tokio::test]
async fn on_behalf_of_with_no_provable_delegate_is_refused_before_any_write() {
    // The personal account names two mailboxes, so neither is provably the
    // user's; without a delegate the send would silently lose the
    // delegation the request asked for.
    for personal in [false, true] {
        let transport = SendTransport::new(false, false, false, false);
        let error = send_message(
            foreign_slot(&transport),
            0,
            Some(ForeignSubmission {
                mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId(
                    "shared".into(),
                )),
                self_address: None,
                personal: personal.then(|| raw_send_slot(&transport)),
                hints: Vec::new(),
            }),
            foreign_send_request(),
        )
        .await
        .expect_err("no delegate, no send");
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::IdentitySelection)
        );
        let reads = if personal {
            vec!["Identity/get"]
        } else {
            Vec::new()
        };
        assert_eq!(transport.method_sequence(), reads);
    }
}

#[tokio::test]
async fn an_address_shaped_login_only_corroborates_the_personal_delegate() {
    // The login is not put on the wire as Sender just because it looks like
    // an address; it picks among the personal identities it names.
    let transport = SendTransport::new(false, false, false, false);
    send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: Some(raw_send_slot(&transport)),
            hints: vec!["SELECTED@example.test".into()],
        }),
        foreign_send_request(),
    )
    .await
    .expect("the login names one personal identity");
    let email = &transport.calls("Email/set")[0]["create"];
    let email = email.as_object().unwrap().values().next().unwrap();
    assert_eq!(email["sender"][0]["email"], "selected@example.test");
    // A login naming no identity is not the delegate either.
    let transport = SendTransport::new(false, false, false, false);
    let error = send_message(
        foreign_slot(&transport),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::OnBehalfOf(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: Some(raw_send_slot(&transport)),
            hints: vec!["login@example.test".into()],
        }),
        foreign_send_request(),
    )
    .await
    .expect_err("two personal mailboxes and an unmatched login prove no delegate");
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentitySelection)
    );
}

#[tokio::test]
async fn foreign_send_files_its_sent_copy_under_the_foreign_id() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.implicit_email_state = Some("email-after-send");
    let primary = send_account(transport);
    let shared: MailAccount = crate::sync::registry::Slot::new(primary.client().clone(), "shared");
    let receipt = send_message(
        (crate::sync::registry::Slot::from_test(shared.clone(), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::As(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: None,
            hints: Vec::new(),
        }),
        foreign_send_request(),
    )
    .await
    .expect("foreign submission succeeds");
    let expected = super::super::foreign::encode_object("shared", "email-created");
    // The receipt id and the Sent copy agree on ownership: a bare native
    // id would route an id-only reader to the primary account.
    assert_eq!(receipt.id, message_ref(&expected));
    assert!(matches!(
        receipt.sent_copy,
        bifrost_types::SentCopy::Filed { id: Some(ref id) } if id.0 == expected
    ));
}

#[tokio::test]
async fn foreign_send_partial_commit_names_the_foreign_email() {
    let transport = SendTransport::new(true, false, false, false);
    let primary = send_account(transport.clone());
    let shared: MailAccount = crate::sync::registry::Slot::new(primary.client().clone(), "shared");
    let error = send_message(
        (crate::sync::registry::Slot::from_test(shared.clone(), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        Some(ForeignSubmission {
            mode: bifrost_types::SendAs::As(bifrost_types::PrincipalId("shared".into())),
            self_address: None,
            personal: None,
            hints: Vec::new(),
        }),
        foreign_send_request(),
    )
    .await
    .expect_err("the rejected submission stays an error");
    let expected = super::super::foreign::encode_object("shared", "email-created");
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].targets(),
        &email_targets(Some(&EmailId::new(expected)))
    );
    // The cleanup destroy still names the native id on the wire.
    let sets = transport.calls("Email/set");
    assert_eq!(sets[1]["destroy"], serde_json::json!(["email-created"]));
}

#[tokio::test]
async fn thread_keyword_patch_batches_at_the_advertised_set_limit() {
    let transport = DeleteThreadTransport::new();
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"] = serde_json::json!(2);
    let client = crate::client::Client::with_transport(
        transport.clone(),
        serde_json::from_value(session).expect("session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());

    set_keyword(
        crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        MutationTarget::Thread(ThreadId(pq("thread-1"))),
        "$seen".into(),
        true,
    )
    .await
    .expect("thread keyword patches honor maxObjectsInSet");

    let calls = transport.calls();
    assert_eq!(
        calls
            .iter()
            .map(|call| call[0].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["Thread/get", "Email/set", "Email/set", "Email/set"]
    );
    assert_eq!(calls[1][1]["update"].as_object().unwrap().len(), 2);
    assert_eq!(calls[2][1]["update"].as_object().unwrap().len(), 2);
    assert_eq!(calls[3][1]["update"].as_object().unwrap().len(), 1);
    for set in &calls[1..] {
        assert!(set[1].get("ifInState").is_none());
    }
}

#[tokio::test]
async fn draft_send_keeps_success_when_the_post_send_state_probe_fails() {
    let transport = SendTransport::new(false, false, true, false);
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-before-send".into()).await;
    let result = draft_send(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        None,
        0,
    )
    .await;

    assert_eq!(
        result.expect("send was committed").id,
        message_ref("email-old")
    );
    assert_eq!(
        transport.method_sequence(),
        vec![
            "EmailSubmission/get",
            "Email/query",
            "Email/get",
            "EmailSubmission/query",
            "Identity/get",
            "Mailbox/get",
            "EmailSubmission/set",
            "Email/get"
        ]
    );
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-before-send")
    );
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1);
    assert!(
        sets[0]["create"][SUBMISSION_CREATE_ID]
            .get("undoStatus")
            .is_none()
    );
}

#[tokio::test]
async fn ambiguous_send_retains_email_and_requires_reconciliation() {
    for reply in ["missing", "decode", "empty", "method"] {
        for raw in [false, true] {
            let mut transport = SendTransport::new(false, false, false, false);
            transport.submission_reply = Some(reply);
            let states = send_state_map();
            let error = if raw {
                send_raw_message(
                    (crate::sync::registry::Slot::from_test(
                        send_account(transport.clone()),
                        Arc::clone(&states),
                    ))
                    .view::<crate::core::capability::Submission>()
                    .unwrap(),
                    Bytes::from_static(b"raw message"),
                    None,
                )
                .await
            } else {
                send_message(
                    (crate::sync::registry::Slot::from_test(
                        send_account(transport.clone()),
                        Arc::clone(&states),
                    ))
                    .view::<crate::core::capability::Submission>()
                    .unwrap(),
                    0,
                    None,
                    basic_send_request(),
                )
                .await
            }
            .expect_err("scripted submission result must fail");
            let destroys = transport
                .calls("Email/set")
                .into_iter()
                .filter(|args| args["destroy"].is_array())
                .count();
            if reply == "method" {
                assert_eq!(destroys, 1, "confirmed method rejection permits cleanup");
            } else {
                assert_eq!(destroys, 0, "ambiguous {reply} must retain the Email");
                assert!(matches!(
                    error.recovery(),
                    bifrost_types::RecoveryClass::Reconcile(_)
                ));
                assert_eq!(
                    error.partial_commit().unwrap().primary().application,
                    Application::Uncertain
                );
                assert_eq!(
                    error.partial_commit().unwrap().steps()[0].effect(),
                    Some(StepEffect::Created)
                );
                assert!(error.partial_commit().unwrap().compensations().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn replacement_failure_preserves_confirmed_cancellation() {
    // Cancellation is verified before replacement so two schedules cannot
    // remain live. Once cancellation is confirmed it cannot be rolled back;
    // failures below therefore return an acknowledged partial outcome that
    // tells the caller the old schedule was canceled and needs reconciling.
    for reply in [
        None,
        Some("missing"),
        Some("decode"),
        Some("empty"),
        Some("method"),
        Some("transport"),
        Some("missing_submission_id"),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.fail_submission = reply != Some("missing_submission_id");
        transport.submission_reply = reply;
        let error = reschedule_send(
            (send_account(transport.clone()))
                .view::<crate::core::capability::Submission>()
                .unwrap(),
            3600,
            bifrost_types::ScheduledSendHandle(pq("old-submission")),
            SystemTime::now() + std::time::Duration::from_secs(60),
        )
        .await
        .expect_err("replacement must fail");
        let sets = transport.calls("EmailSubmission/set");
        assert_eq!(sets.len(), 2);
        assert_eq!(
            sets[0]["update"]["old-submission"]["undoStatus"],
            "canceled"
        );
        assert!(sets[1]["create"].is_object());
        assert_eq!(error.operation(), Some(AccountOperation::RescheduleSend));
        assert_eq!(
            error.partial_commit().unwrap().steps()[0].effect(),
            Some(StepEffect::Cancelled)
        );
        if reply.is_none() || reply == Some("method") {
            assert!(error.recovery().is_terminal());
        } else {
            assert!(error.recovery().requires_reconciliation());
        }
    }
}

#[tokio::test]
async fn failed_send_message_submission_best_effort_destroys_created_email() {
    let transport = SendTransport::new(true, false, false, false);
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-state-before-create".into()).await;
    let result = send_message(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await;

    assert!(
        result.is_err(),
        "the rejected submission must remain an error"
    );
    let sets = transport.calls("Email/set");
    assert_eq!(sets.len(), 2, "create, followed by best-effort destroy");
    assert!(sets[0]["create"].is_object());
    assert_eq!(sets[1]["destroy"], serde_json::json!(["email-created"]));
    assert_eq!(sets[1]["ifInState"], "email-created-state");
    let submissions = transport.calls("EmailSubmission/set");
    assert_eq!(submissions.len(), 1);
    assert!(
        submissions[0]["create"][SUBMISSION_CREATE_ID]
            .get("undoStatus")
            .is_none()
    );
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-deleted-state")
    );
}

/// An acknowledged immediate send whose Email the server named nowhere went
/// out: it is a receipt correlated by the submission id (or a minted token
/// when the submission is unnamed too), never an error inviting a resend and
/// never an empty `ObjectId`. The unattributed filing is unconfirmed, and
/// the staging record warns with no target. The Email is never destroyed.
#[tokio::test]
async fn acknowledged_send_with_an_unnamed_email_is_a_correlated_receipt() {
    for (reply, expected_prefix) in [
        ("missing_email_id", "jmap-submission:"),
        ("missing_both_ids", "jmap-local:"),
    ] {
        for raw in [false, true] {
            let mut transport = SendTransport::new(false, false, false, false);
            transport.submission_reply = Some(reply);
            transport.implicit_email_state = Some("email-after-send");
            let account = crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            )
            .view::<crate::core::capability::Submission>()
            .unwrap();
            let receipt = if raw {
                send_raw_message(account, Bytes::from_static(b"raw message"), None).await
            } else {
                send_message(account, 0, None, basic_send_request()).await
            }
            .expect("an acknowledged submission is a sent message");
            match &receipt.id {
                bifrost_types::SubmissionRef::Correlation(token) => {
                    assert!(token.0.starts_with(expected_prefix), "{token:?}");
                    if reply == "missing_email_id" {
                        assert_eq!(token.0, format!("jmap-submission:{}", pq("new-submission")));
                    }
                }
                other => panic!("{reply} raw={raw}: {other:?}"),
            }
            assert!(
                matches!(receipt.sent_copy, bifrost_types::SentCopy::Uncertain { .. }),
                "{receipt:?}"
            );
            let staging = receipt.staging.expect("the working copy is warned about");
            assert_eq!(staging.email, None);
            assert_eq!(staging.outcome, bifrost_types::StagingOutcome::Unconfirmed);
            assert_eq!(transport.calls("EmailSubmission/set").len(), 1);
            assert!(
                transport
                    .calls("Email/set")
                    .iter()
                    .all(|set| set.get("destroy").is_none())
            );
        }
    }
}

/// Both send doors ask for `createdIds`, and an Email the create answer left
/// unnamed is identified by its entry: the receipt names it and the implicit
/// filing is attributed to it. An entry that disagrees with the submission's
/// echo, or a malformed one, identifies nothing. The double answers
/// `createdIds` only to a request that asked for it, so the identified
/// receipt also proves the ask.
#[tokio::test]
async fn created_ids_name_an_email_the_create_answer_left_unnamed() {
    let send = |transport: &SendTransport, raw: bool| {
        let account = crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            send_state_map(),
        )
        .view::<crate::core::capability::Submission>()
        .unwrap();
        async move {
            if raw {
                send_raw_message(account, Bytes::from_static(b"raw message"), None).await
            } else {
                send_message(account, 0, None, basic_send_request()).await
            }
        }
    };
    for raw in [false, true] {
        let creation = if raw { "i0" } else { "c0" };
        let named: &'static str = if raw {
            r#"{"i0":"email-created","submit0":"new-submission"}"#
        } else {
            r#"{"c0":"email-created","submit0":"new-submission"}"#
        };
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some("missing_email_id");
        transport.implicit_email_state = Some("email-after-send");
        transport.created_ids_reply = Some(named);
        let receipt = send(&transport, raw).await.expect("a sent message");
        assert_eq!(
            receipt.id,
            bifrost_types::SubmissionRef::Message(ObjectId(pq("email-created"))),
            "{creation}"
        );
        assert!(
            matches!(receipt.sent_copy, bifrost_types::SentCopy::Filed { .. }),
            "{receipt:?}"
        );
        assert!(receipt.staging.is_none());

        let disagreeing: &'static str = if raw {
            r#"{"i0":"email-other"}"#
        } else {
            r#"{"c0":"email-other"}"#
        };
        let repeated: &'static str = if raw {
            r#"{"i0":"email-created","i0":"email-other"}"#
        } else {
            r#"{"c0":"email-created","c0":"email-other"}"#
        };
        for (reply, echo) in [
            (disagreeing, Some("email-created")),
            (repeated, None),
            (r#"{"c0":42,"i0":42}"#, None),
            ("[]", None),
        ] {
            let mut transport = SendTransport::new(false, false, false, false);
            transport.submission_reply = Some("missing_email_id");
            transport.submission_echo = echo;
            transport.created_ids_reply = Some(reply);
            let error = send(&transport, raw)
                .await
                .expect_err("contradictory evidence identifies nothing");
            assert_eq!(
                error.kind(),
                &bifrost_types::AccountErrorKind::Protocol(
                    bifrost_types::ProtocolErrorKind::ContractViolation
                ),
                "{reply}"
            );
        }
    }
}

/// A scheduled send whose submission and Email were both left unnamed is
/// still a queued send: `ScheduledUnidentified` over a minted token, never a
/// partial error.
#[tokio::test]
async fn a_scheduled_send_naming_neither_id_is_scheduled_unidentified() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("missing_both_ids");
    transport.implicit_email_state = Some("email-after-send");
    let mut request = basic_send_request();
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
    let receipt = send_message(
        crate::sync::registry::Slot::from_test(send_account(transport), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        request,
    )
    .await
    .expect("an acknowledged schedule is a queued send");
    assert!(
        matches!(
            &receipt.id,
            bifrost_types::SubmissionRef::ScheduledUnidentified(token)
                if token.0.starts_with("jmap-local:")
        ),
        "{receipt:?}"
    );
}

/// A submission echoing an Email beside a create the server refused is a
/// contradiction: it stays a partial error that reconciles, with the
/// submission committed and no Email step asserting what the create refused.
#[tokio::test]
async fn a_refused_create_beside_an_acknowledged_submission_records_no_email() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("refused_email");
    transport.submission_echo = Some("email-elsewhere");
    let error = send_message(
        crate::sync::registry::Slot::from_test(send_account(transport), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .expect_err("a contradiction identifies nothing");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::ContractViolation
        )
    );
    let record = error.partial_commit().expect("the submission is recorded");
    assert!(
        record
            .steps()
            .iter()
            .all(|step| step.effect() != Some(StepEffect::Created)),
        "{record:?}"
    );
    assert!(
        record
            .steps()
            .iter()
            .any(|step| step.effect() == Some(StepEffect::Submitted))
    );
}

/// A scheduled send whose Email create named no id but whose submission
/// did is a queued send with its handle, not a partial error. Without an id
/// the implicit filing cannot be attributed: a method that answered is an
/// unconfirmed Sent copy, a method-level refusal proves nothing was filed,
/// and the staging record keeps its warning with no Email to name.
#[tokio::test]
async fn a_scheduled_send_missing_its_email_id_keeps_its_handle() {
    for (implicit_answer, filed_refused) in [("applied", false), ("method", true)] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some("missing_email_id");
        transport.implicit_email_state = Some("email-after-send");
        transport.implicit_answer = implicit_answer;
        let states = send_state_map();
        state_cache::set(&states, "primary", "email-state-before-create".into()).await;
        let mut request = basic_send_request();
        request.scheduled =
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
        let receipt = send_message(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                Arc::clone(&states),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            usize::MAX,
            None,
            request,
        )
        .await
        .expect("a schedule with a known handle is a queued send");
        assert_eq!(
            receipt.id,
            bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(pq(
                "new-submission"
            )))
        );
        let staging = receipt
            .staging
            .as_ref()
            .expect("the working copy is warned about");
        assert_eq!(staging.email, None);
        assert_eq!(
            staging.outcome,
            if filed_refused {
                bifrost_types::StagingOutcome::Refused
            } else {
                bifrost_types::StagingOutcome::Unconfirmed
            }
        );
        if filed_refused {
            assert!(
                matches!(receipt.sent_copy, bifrost_types::SentCopy::NotFiled { .. }),
                "{receipt:?}"
            );
        } else {
            assert!(
                matches!(receipt.sent_copy, bifrost_types::SentCopy::Uncertain { .. }),
                "{receipt:?}"
            );
            // The unattributed implicit transition is still observed.
            assert_eq!(
                state_cache::guard(&states, "primary").await.as_deref(),
                Some("email-after-send")
            );
        }
    }
}

/// A submission that echoes the `emailId` it submitted identifies the
/// Email when the create answer named none, so the send reports as usual.
#[tokio::test]
async fn a_submission_echoing_its_email_id_identifies_the_sent_email() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("missing_email_id");
    transport.submission_echo = Some("email-created");
    let receipt = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .expect("the echoed id identifies the sent Email");
    assert_eq!(receipt.id, message_ref("email-created"));
}

/// An Email create and a submission naming different Emails identify
/// neither: the send reports the acknowledged contradiction rather than
/// hand back an Email target nobody can vouch for.
#[tokio::test]
async fn a_submission_naming_another_email_is_a_contradiction() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_echo = Some("email-elsewhere");
    let error = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .expect_err("two Email ids for one send");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::ContractViolation
        )
    );
    assert!(error.recovery().requires_reconciliation(), "{error:?}");
}

/// A cancel the server refuses per id names the submission either way, and
/// keeps a vanished schedule apart from one it can no longer withdraw.
#[tokio::test]
async fn a_refused_cancel_tells_a_gone_schedule_from_a_released_one() {
    use bifrost_types::{AccountErrorKind, RequestErrorKind, ResourceKind};
    for (code, expected) in [
        (
            "notFound",
            AccountErrorKind::NotFound(ResourceKind::Message),
        ),
        (
            "cannotUnsend",
            AccountErrorKind::Request(RequestErrorKind::PreconditionFailed),
        ),
    ] {
        let mut transport = SendTransport::new(false, true, false, false);
        transport.cancel_error = code;
        let error = cancel_scheduled_send(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            bifrost_types::ScheduledSendHandle(pq("old-submission")),
        )
        .await
        .expect_err("the cancel was refused");
        assert_eq!(error.kind(), &expected, "{code}: {error:?}");
        assert_eq!(
            error.scope(),
            Some(&ErrorScope::Submission {
                id: ObjectId(pq("old-submission"))
            }),
            "{code}"
        );
        assert!(!error.recovery().requires_reconciliation(), "{code}");
    }
}

/// A draft a pending or final submission already names is not sent again,
/// even while a failed Sent move left `$draft` on it.
#[tokio::test]
async fn draft_send_refuses_a_draft_already_submitted() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_query_ids = vec!["old-submission"];
    let error = draft_send(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        None,
        0,
    )
    .await
    .expect_err("a submitted draft is not sent twice");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::DraftSend)
    );
    assert_eq!(
        transport.method_sequence(),
        [
            "EmailSubmission/get",
            "Email/query",
            "Email/get",
            "EmailSubmission/query"
        ]
    );
}

#[tokio::test]
async fn draft_send_refuses_multiple_from_fields_before_staging_or_submission() {
    for (scheduled, origination) in [
        (None, None),
        (
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800)),
            None,
        ),
        (None, Some(pressed_send())),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.draft_from_fields = vec![" other@elsewhere.test", " identity@example.test"];
        let error = draft_send_at(
            crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            )
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            bifrost_types::DraftHandle(pq("email-old")),
            None,
            scheduled,
            origination,
            u32::MAX as usize,
        )
        .await
        .expect_err("a second From field makes the draft author ambiguous");

        assert!(matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
        ));
        assert!(transport.uploads().is_empty());
        assert!(transport.calls("Email/import").is_empty());
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

async fn draft_send_against(
    transport: &SendTransport,
) -> Result<bifrost_types::SendReceipt, AccountError> {
    draft_send(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        None,
        0,
    )
    .await
}

async fn draft_send_stamped(
    transport: &SendTransport,
    origination: Option<SystemTime>,
) -> Result<bifrost_types::SendReceipt, AccountError> {
    draft_send_at(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("email-old")),
        None,
        None,
        origination,
        0,
    )
    .await
}

/// 2023-11-14 22:13:20 UTC, the moment the user pressed Send.
fn pressed_send() -> SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
}

#[tokio::test]
async fn jmap_preserves_an_acknowledged_submission_despite_a_refused_import() {
    for reply in ["import_mismatch", "refused_email"] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some(reply);
        transport.submission_echo = Some("email-elsewhere");
        let result = draft_send_stamped(&transport, Some(pressed_send())).await;
        assert_eq!(transport.calls("EmailSubmission/set").len(), 1, "{reply}");
        let error = result.expect_err("the import contradicts the submission");
        let record = error.partial_commit().expect("the submission is recorded");
        assert!(
            record
                .steps()
                .iter()
                .any(|step| step.effect() == Some(StepEffect::Submitted))
        );
        assert!(
            record
                .steps()
                .iter()
                .all(|step| step.effect() != Some(StepEffect::Created))
        );
        assert!(transport.calls("Email/set").is_empty());
    }
}

/// An origination instant sends a staging Email restamped with it, imported
/// and submitted in one request, the import guarded by the state the draft
/// was proved live at, the submission referencing the import; once accepted,
/// the draft is retired.
#[tokio::test]
async fn a_draft_sent_with_an_origination_instant_goes_out_restamped() {
    let transport = SendTransport::new(false, false, false, false);
    let receipt = draft_send_stamped(&transport, Some(pressed_send()))
        .await
        .expect("the restamped draft is sent");

    let uploaded = String::from_utf8(transport.uploads()[0].clone()).unwrap();
    assert!(
        uploaded.contains("Date: Tue, 14 Nov 2023 22:13:20 +0000"),
        "{uploaded}"
    );
    assert!(
        !uploaded.contains("2001"),
        "the stored Date is gone: {uploaded}"
    );
    assert!(
        !uploaded.contains("draft@example.test"),
        "a fresh Message-ID: {uploaded}"
    );
    assert!(uploaded.ends_with("\r\n\r\nbody\r\n"), "{uploaded}");

    let request = transport
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|calls| calls.iter().any(|call| call[0] == "Email/import"))
        .cloned()
        .expect("an import request");
    let methods = request
        .iter()
        .map(|call| call[0].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(methods, ["Email/import", "EmailSubmission/set"]);
    let import = &request[0][1];
    assert_eq!(import["ifInState"], "email-state");
    let staged = import["emails"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    let keywords = staged["keywords"].as_object().unwrap();
    assert!(keywords.contains_key(&link_to("email-old")), "{keywords:?}");
    assert!(
        !keywords.keys().any(|k| k.eq_ignore_ascii_case("$draft")),
        "a staging Email is outside the draft lifecycle"
    );
    let submit = &request[1][1];
    assert_eq!(submit["ifInState"], "submission-state");
    assert_eq!(submit["create"]["submit0"]["emailId"], "#i0");

    let retired = transport
        .calls("Email/set")
        .into_iter()
        .filter(|call| call["destroy"] == serde_json::json!(["email-old"]))
        .collect::<Vec<_>>();
    assert_eq!(retired.len(), 1, "the draft is retired once");
    assert_eq!(retired[0]["ifInState"], "email-state");
    assert!(receipt.draft_discard.is_none());
    assert!(matches!(
        &receipt.id,
        bifrost_types::SubmissionRef::Message(id) if id.0 == pq("email-created")
    ));
}

/// The keywords of each staging import, in order.
fn staged_keywords(transport: &SendTransport) -> Vec<serde_json::Value> {
    transport
        .calls("Email/import")
        .iter()
        .map(|call| call["emails"]["i0"]["keywords"].clone())
        .collect()
}

/// The restamped copy has the flags and labels the user set on the draft. A
/// marker of the draft's own past says nothing about the copy and stays off.
#[tokio::test]
async fn a_restamped_draft_keeps_the_users_keywords() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.draft_keywords = Some(serde_json::json!({
        "$DrAfT": true, "$flagged": true, "$important": true, "Project-X": true,
        "$bifrost-draft-save-01": true, "$bifrost-sent-for-ab": true,
        "$bifrost-source-ab": true, "$bifrost-accepted-ab": true,
    }));
    draft_send_stamped(&transport, Some(pressed_send()))
        .await
        .expect("sent");
    assert_eq!(
        staged_keywords(&transport),
        [serde_json::json!({
            "$seen": true, "$flagged": true, "$important": true, "project-x": true,
            (link_to("email-old")): true, (placeholder()): true,
            (links_for("email-old")[1].as_str()): true,
        })]
    );
}

/// A message goes out even when the server will not take its flags: the
/// import is repeated once without them, and once more without `$seen`, whatever
/// the moved-state retries used up. A refusal
/// the keywords did not cause is reported as itself.
#[tokio::test]
async fn an_import_refused_for_its_keywords_is_sent_without_the_users() {
    let mandatory = keyword_row([links_for("email-old"), vec![placeholder()]].concat());
    for (refusal, limit, mismatches, sent) in [
        (serde_json::json!({"type": "tooManyKeywords"}), 4, 0, true),
        (serde_json::json!({"type": "tooManyKeywords"}), 3, 0, true),
        (serde_json::json!({"type": "tooManyKeywords"}), 3, 2, true),
        (
            serde_json::json!({"type": "invalidProperties", "properties": ["keywords/$flagged"]}),
            3,
            0,
            true,
        ),
        // The mandatory set is refused too, and that refusal is told.
        (serde_json::json!({"type": "tooManyKeywords"}), 2, 0, false),
        (
            serde_json::json!({"type": "invalidProperties"}),
            3,
            0,
            false,
        ),
        (
            serde_json::json!({
                "type": "invalidProperties", "properties": ["keywords", "mailboxIds"]
            }),
            3,
            0,
            false,
        ),
        (serde_json::json!({"type": "overQuota"}), 3, 0, false),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.draft_keywords = Some(serde_json::json!({"$draft": true, "$flagged": true}));
        transport.import_keyword_limit = Some((limit, refusal.clone()));
        transport.create_mismatches = Arc::new(std::sync::atomic::AtomicUsize::new(mismatches));
        let result = draft_send_stamped(&transport, Some(pressed_send())).await;
        let mut unflagged = mandatory.clone();
        unflagged["$seen"] = serde_json::json!(true);
        let mut full = unflagged.clone();
        full["$flagged"] = serde_json::json!(true);
        let mut expected = vec![full; mismatches + 1];
        if sent || limit == 2 {
            expected.push(unflagged);
            if limit < 4 {
                expected.push(mandatory.clone());
            }
        }
        assert_eq!(result.is_ok(), sent, "{refusal}: {result:?}");
        assert_eq!(staged_keywords(&transport), expected, "{refusal}");
        assert_eq!(transport.uploads().len(), 1);
        if refusal["type"] == "overQuota" {
            let error = result.unwrap_err();
            assert!(format!("{error:?}").contains("OverQuota"), "{error:?}");
        }
    }
}

/// A held import asks a server that refused more for no keyword but those the
/// send needs, and acceptance then asks for none more.
#[tokio::test]
async fn a_held_import_without_the_users_keywords_needs_only_five() {
    for (keywords, imports) in [
        (serde_json::json!({"$draft": true, "$seen": true}), 2),
        (serde_json::json!({"$draft": true, "$flagged": true}), 3),
    ] {
        let mut transport = declining_transport();
        transport.draft_keywords = Some(keywords);
        transport.import_keyword_limit = Some((5, serde_json::json!({"type": "tooManyKeywords"})));
        draft_send_declined(&transport, true, Some(pressed_send()))
            .await
            .expect("scheduled");
        let staged = staged_keywords(&transport);
        assert_eq!(staged.len(), imports);
        let last = staged.last().unwrap().as_object().unwrap();
        assert_eq!(last.len(), 5, "{last:?}");
        assert_eq!(
            transport.calls("EmailSubmission/set")[imports - 1]["onSuccessUpdateEmail"]["#submit0"],
            acceptance()
        );
    }
}

/// Without an instant the stored Email is submitted as it stands: no
/// download, no import, no retirement.
#[tokio::test]
async fn a_draft_sent_without_an_instant_submits_the_stored_email() {
    let transport = SendTransport::new(false, false, false, false);
    draft_send_stamped(&transport, None)
        .await
        .expect("the draft is sent");
    assert!(transport.uploads().is_empty());
    assert!(transport.calls("Email/import").is_empty());
    assert_eq!(
        transport.calls("EmailSubmission/set")[0]["create"]["submit0"]["emailId"],
        "email-old"
    );
}

/// A refused submission of a staging Email removes it: only this request
/// could have submitted it.
#[tokio::test]
async fn a_refused_restamped_send_removes_its_staging_email() {
    let transport = SendTransport::new(true, false, false, false);
    draft_send_stamped(&transport, Some(pressed_send()))
        .await
        .expect_err("the relay refused the recipients");
    let destroys = transport
        .calls("Email/set")
        .into_iter()
        .filter(|call| call["destroy"].is_array())
        .collect::<Vec<_>>();
    assert_eq!(destroys.len(), 1);
    assert_eq!(destroys[0]["destroy"], serde_json::json!(["email-created"]));
    assert_eq!(destroys[0]["ifInState"], "email-imported-state");
}

/// A submitted staging Email is this draft's send, already accepted (a lost
/// answer, a caller that died before recording it, a rival call that won):
/// the call completes it, retiring the draft, and never submits again.
#[tokio::test]
async fn a_draft_whose_staging_email_was_submitted_completes_without_sending_again() {
    for origination in [None, Some(pressed_send())] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.stagings = vec!["email-staged".into()];
        transport.staging_sent = true;
        let receipt = draft_send_stamped(&transport, origination)
            .await
            .expect("the earlier send is reported");
        assert!(transport.calls("EmailSubmission/set").is_empty());
        assert!(transport.calls("Email/import").is_empty());
        assert!(matches!(
            &receipt.id,
            bifrost_types::SubmissionRef::Message(id) if id.0 == pq("email-staged")
        ));
        assert!(
            transport
                .calls("Email/set")
                .iter()
                .any(|call| call["destroy"] == serde_json::json!(["email-old"])),
            "the leftover draft is retired"
        );
    }
}

/// An unsubmitted staging Email belongs to a request that will never submit
/// it again (or is still in flight); `draft_send` does not reuse it.
#[tokio::test]
async fn an_unsubmitted_staging_email_is_never_reused() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.stagings = vec!["email-staged".into()];
    draft_send_stamped(&transport, Some(pressed_send()))
        .await
        .expect("sent with its own staging Email");
    assert_eq!(
        transport.calls("EmailSubmission/set")[0]["create"]["submit0"]["emailId"],
        "#i0"
    );
}

/// An out-of-range instant is refused before any wire contact, as every
/// provider refuses one RFC 5322 cannot write.
#[tokio::test]
async fn a_draft_send_refuses_an_out_of_range_instant_before_any_wire_contact() {
    let transport = SendTransport::new(false, false, false, false);
    let error = draft_send_stamped(
        &transport,
        Some(std::time::UNIX_EPOCH - std::time::Duration::from_secs(3_000_000_000)),
    )
    .await
    .expect_err("an 1874 instant is out of range");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(_)
    ));
    assert!(transport.method_sequence().is_empty());
}

/// Two sends of one draft: the other caller's submission lands between this
/// call's eligibility query and its create, so the create's `ifInState`
/// answers `stateMismatch`, and the re-run preflight finds the winner and
/// refuses. The message goes out once.
#[tokio::test]
async fn a_draft_send_that_loses_the_race_does_not_send_again() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.create_mismatches = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    transport.mismatch_is_rival_send = true;
    let error = draft_send_against(&transport)
        .await
        .expect_err("the draft was already sent by the winner");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::DraftSend)
    );
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1, "no second guarded create");
    assert_eq!(sets[0]["ifInState"], "submission-state");
    assert_eq!(transport.calls("EmailSubmission/query").len(), 2);
}

/// Unrelated submission traffic moves the state too: the send re-reads and
/// submits again, a bounded number of times, then reports the mismatch.
#[tokio::test]
async fn a_draft_send_retries_past_unrelated_submission_churn() {
    let transport = SendTransport::new(false, false, false, false);
    transport
        .create_mismatches
        .store(2, std::sync::atomic::Ordering::Relaxed);
    draft_send_against(&transport)
        .await
        .expect("the third guarded create lands");
    assert_eq!(transport.calls("EmailSubmission/set").len(), 3);

    let transport = SendTransport::new(false, false, false, false);
    transport
        .create_mismatches
        .store(3, std::sync::atomic::Ordering::Relaxed);
    let error = draft_send_against(&transport)
        .await
        .expect_err("churn past the bound is reported");
    assert!(
        error.partial_commit().is_none(),
        "nothing was sent: {error:?}"
    );
    assert_eq!(transport.calls("EmailSubmission/set").len(), 3);
}

/// An Email create the server answers in neither `created` nor `notCreated`
/// may still have landed, so a draft create is a partial response that
/// reconciles, never the terminal `MissingField` of a create that came back
/// without its id. Beside an acknowledged submission it certainly landed.
#[tokio::test]
async fn an_omitted_email_create_answer_is_a_partial_response() {
    let partial = bifrost_types::AccountErrorKind::Protocol(
        bifrost_types::ProtocolErrorKind::PartialResponse,
    );
    let omitting = || {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some("omitted_email");
        transport
    };

    let draft = draft_create(
        crate::sync::registry::Slot::from_test(send_account(omitting()), send_state_map()),
        bifrost_types::DraftPatch::default(),
    )
    .await
    .expect_err("an omitted draft create answer");
    assert_eq!(draft.kind(), &partial, "{draft:?}");
    assert!(draft.recovery().requires_reconciliation(), "{draft:?}");

    let transport = omitting();
    let send = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    // Beside an acknowledged submission the omission proves nothing is
    // missing but the id: the submission referenced the create by its
    // creation id, which resolves only once the Email exists, so the send
    // went out and is a correlated receipt.
    .expect("an omitted Email create answer after an acknowledged submission");
    assert!(
        matches!(send.id, bifrost_types::SubmissionRef::Correlation(_)),
        "{send:?}"
    );
    assert_eq!(transport.calls("Email/set").len(), 1, "no cleanup destroy");

    let raw = send_raw_message(
        (crate::sync::registry::Slot::from_test(send_account(omitting()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        Bytes::from_static(b"raw message"),
        None,
    )
    .await
    .expect("an omitted Email import answer after an acknowledged submission");
    assert!(
        matches!(raw.id, bifrost_types::SubmissionRef::Correlation(_)),
        "{raw:?}"
    );
}

/// A proven send refusal leaves unidentified or unproven working copies
/// as residual evidence, without gating retry or destroying the Email.
#[tokio::test]
async fn a_refused_send_records_an_unidentified_email_without_gating_the_retry() {
    for raw in [false, true] {
        for reply in ["missing_email_id", "omitted_email"] {
            let mut transport = SendTransport::new(true, false, false, false);
            transport.submission_reply = Some(reply);
            let slot = (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap();
            let error = if raw {
                send_raw_message(slot, Bytes::from_static(b"raw message"), None).await
            } else {
                send_message(slot, 0, None, basic_send_request()).await
            }
            .expect_err("the submission was refused");
            assert!(
                transport
                    .calls("Email/set")
                    .iter()
                    .all(|call| call.get("destroy").is_none()),
                "{reply}: nothing unidentified is destroyed"
            );
            let record = error.partial_commit().expect("the Email leg is recorded");
            assert_eq!(record.primary().application, Application::NotApplied);
            let step = &record.steps()[0];
            assert_eq!(step.effect(), Some(StepEffect::Created));
            assert!(step.targets().refs.is_empty() && !step.targets().complete);
            assert_eq!(step.replay(), bifrost_types::StepReplay::AuxiliaryResidual);
            match (reply, step.outcome()) {
                ("missing_email_id", bifrost_types::StepOutcome::Committed)
                | (
                    "omitted_email",
                    bifrost_types::StepOutcome::Failed {
                        application: Application::Uncertain,
                        ..
                    },
                ) => {}
                _ => panic!("{reply}: {step:?}"),
            }
            assert_eq!(record.plan().residual, vec![step.id()]);
            assert!(record.plan().gating.is_empty(), "{reply}: {record:?}");
            assert_eq!(error.recovery(), error.leg_recovery());
        }
    }
}

/// A refused send whose Email create answered no id has the Email named
/// from `createdIds`, so the user can find the working copy, and it is still
/// never destroyed: only an id the create's own answer named is cleaned up.
/// The refusal stays a retryable refusal.
#[tokio::test]
async fn a_refused_send_names_its_email_from_created_ids_without_destroying_it() {
    for raw in [false, true] {
        let listed: &'static str = if raw {
            r#"{"i0":"email-created"}"#
        } else {
            r#"{"c0":"email-created"}"#
        };
        let mut transport = SendTransport::new(true, false, false, false);
        transport.submission_reply = Some("missing_email_id");
        transport.created_ids_reply = Some(listed);
        let slot = crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            send_state_map(),
        )
        .view::<crate::core::capability::Submission>()
        .unwrap();
        let error = if raw {
            send_raw_message(slot, Bytes::from_static(b"raw message"), None).await
        } else {
            send_message(slot, 0, None, basic_send_request()).await
        }
        .expect_err("the submission was refused");
        assert!(
            transport
                .calls("Email/set")
                .iter()
                .all(|call| call.get("destroy").is_none()),
            "{raw}: an Email named only by createdIds is never destroyed"
        );
        let record = error
            .partial_commit()
            .expect("the created Email is recorded");
        assert_eq!(record.primary().application, Application::NotApplied);
        let step = &record.steps()[0];
        assert_eq!(step.effect(), Some(StepEffect::Created));
        assert!(
            step.targets().complete && format!("{:?}", step.targets()).contains("email-created"),
            "{raw}: {record:?}"
        );
        assert!(record.plan().gating.is_empty(), "{raw}: {record:?}");
    }
}

/// A submission refusal beside a `createdIds` entry for the submission is
/// contradicted by the server's own record of a create: the send may be
/// queued, so it is uncertain and its Email is not cleaned up. A map that
/// is not an object names no submission and leaves the refusal standing;
/// as identity evidence for the Email it is contradictory, so the Email is
/// not cleaned up either.
#[tokio::test]
async fn a_refusal_beside_a_listed_submission_is_uncertain() {
    for (listed, uncertain) in [
        (r#"{"submit0":"new-submission","c0":"email-created"}"#, true),
        (r#"{"submit0":42,"c0":"email-created"}"#, true),
        ("[]", false),
    ] {
        let mut transport = SendTransport::new(true, false, false, false);
        transport.created_ids_reply = Some(listed);
        let error = send_message(
            crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            )
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            0,
            None,
            basic_send_request(),
        )
        .await
        .expect_err("not a success");
        let destroyed = transport
            .calls("Email/set")
            .iter()
            .any(|call| call.get("destroy").is_some());
        assert!(!destroyed, "{listed}: {error:?}");
        let record = error.partial_commit().expect("a record");
        let expected = if uncertain {
            Application::Uncertain
        } else {
            Application::NotApplied
        };
        assert_eq!(record.primary().application, expected, "{listed}");
    }
    // The same refusal with no map cleans up the Email its answer named.
    let transport = SendTransport::new(true, false, false, false);
    send_message(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .expect_err("refused");
    assert!(
        transport
            .calls("Email/set")
            .iter()
            .any(|call| call.get("destroy").is_some())
    );
}

/// A scheduled send whose submission create answered no id takes its handle
/// from the `createdIds` entry for `submit0`; an entry that disagrees with
/// the answer, or an empty one, names no handle and the send stays a queued
/// `ScheduledUnidentified`.
#[tokio::test]
async fn a_scheduled_send_recovers_its_handle_from_created_ids() {
    let schedule = |reply: &'static str, created_ids: &'static str| {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some(reply);
        transport.implicit_email_state = Some("email-after-send");
        transport.created_ids_reply = Some(created_ids);
        let mut request = basic_send_request();
        request.scheduled =
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
        async move {
            send_message(
                crate::sync::registry::Slot::from_test(send_account(transport), send_state_map())
                    .view::<crate::core::capability::Submission>()
                    .unwrap(),
                usize::MAX,
                None,
                request,
            )
            .await
            .expect("an acknowledged schedule is a queued send")
            .id
        }
    };
    assert_eq!(
        schedule(
            "missing_submission_id",
            r#"{"submit0":"listed-submission"}"#
        )
        .await,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(pq(
            "listed-submission"
        )))
    );
    assert_eq!(
        schedule("named", r#"{"submit0":"new-submission"}"#).await,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(pq(
            "new-submission"
        )))
    );
    for (reply, created_ids) in [
        ("named", r#"{"submit0":"other-submission"}"#),
        ("missing_submission_id", r#"{"submit0":""}"#),
    ] {
        let id = schedule(reply, created_ids).await;
        assert!(
            matches!(id, bifrost_types::SubmissionRef::ScheduledUnidentified(_)),
            "{created_ids}: {id:?}"
        );
    }
}

#[tokio::test]
async fn failed_raw_send_submission_best_effort_destroys_imported_email() {
    let transport = SendTransport::new(true, false, false, false);
    let states = send_state_map();
    state_cache::set(&states, "primary", "email-state-before-import".into()).await;
    let result = send_raw_message(
        (crate::sync::registry::Slot::from_test(
            send_account(transport.clone()),
            Arc::clone(&states),
        ))
        .view::<crate::core::capability::Submission>()
        .unwrap(),
        Bytes::from_static(b"raw message"),
        None,
    )
    .await;

    assert!(
        result.is_err(),
        "the rejected submission must remain an error"
    );
    let imports = transport.calls("Email/import");
    assert_eq!(imports.len(), 1);
    let destroys = transport.calls("Email/set");
    assert_eq!(destroys.len(), 1, "the imported email is destroyed");
    assert_eq!(destroys[0]["destroy"], serde_json::json!(["email-created"]));
    assert_eq!(destroys[0]["ifInState"], "email-imported-state");
    let submissions = transport.calls("EmailSubmission/set");
    assert_eq!(submissions.len(), 1);
    assert!(
        submissions[0]["create"][SUBMISSION_CREATE_ID]
            .get("undoStatus")
            .is_none()
    );
    assert_eq!(
        state_cache::guard(&states, "primary").await.as_deref(),
        Some("email-deleted-state")
    );
}

#[tokio::test]
async fn created_draft_with_missing_email_id_is_an_unidentified_success() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("missing_email_id");
    let created = draft_create(
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()),
        bifrost_types::DraftPatch::default(),
    )
    .await
    .expect("the draft was saved; a missing id never becomes a failure");

    crate::sync::error::assert_unidentified_create(&created);
}

#[tokio::test]
async fn scheduled_send_omits_server_owned_undo_status() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.save_to_sent = Some(false);
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
    let result = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        request,
    )
    .await;

    assert_eq!(
        result.expect("scheduled send was committed").id,
        bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(pq(
            "new-submission"
        )))
    );
    let submissions = transport.calls("EmailSubmission/set");
    assert_eq!(submissions.len(), 1);
    let create = &submissions[0]["create"][SUBMISSION_CREATE_ID];
    assert!(create.get("undoStatus").is_none());
    assert!(create["envelope"]["mailFrom"]["parameters"]["holduntil"].is_string());
}

/// A scheduled send that declines its Sent copy keeps its Email, held, so
/// the schedule can still be moved: created without `$draft`, carrying the
/// hold keyword and the digest of the Message-ID minted for it and its
/// Drafts mailbox, and submitted with no `onSuccess*` action at all.
#[tokio::test]
async fn a_scheduled_send_without_a_sent_copy_holds_its_email() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.save_to_sent = Some(false);
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
    let receipt = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        request,
    )
    .await
    .expect("scheduled send was committed");
    assert!(matches!(
        receipt.sent_copy,
        bifrost_types::SentCopy::NotRequested
    ));
    assert!(receipt.staging.is_none());

    let submissions = transport.calls("EmailSubmission/set");
    assert_eq!(submissions.len(), 1);
    assert!(submissions[0].get("onSuccessDestroyEmail").is_none());
    assert!(submissions[0].get("onSuccessUpdateEmail").is_none());

    let create = transport.calls("Email/set")[0]["create"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let message_id = create["messageId"][0]
        .as_str()
        .expect("a minted Message-ID");
    let [hold, digest] =
        super::held_send::hold_keywords(message_id, &crate::mailbox::MailboxId::new("drafts"));
    assert_eq!(
        create["keywords"],
        serde_json::json!({hold.as_str(): true, digest.as_str(): true})
    );
    assert_eq!(create["mailboxIds"], serde_json::json!({"drafts": true}));

    // The caller's own Message-ID is kept, and is what the hold binds to.
    let mut request = basic_send_request();
    request.save_to_sent = Some(false);
    request.message_id = Some("journal@example.test".into());
    let transport = SendTransport::new(false, false, false, false);
    send_message(
        send_account(transport.clone()).view().unwrap(),
        0,
        None,
        request,
    )
    .await
    .expect("sent");
    let create = transport.created_email().unwrap();
    assert_eq!(
        create["messageId"],
        serde_json::json!(["journal@example.test"])
    );
    let [_, digest] = super::held_send::hold_keywords(
        "journal@example.test",
        &crate::mailbox::MailboxId::new("drafts"),
    );
    assert_eq!(create["keywords"][digest.as_str()], true);
}

/// An acknowledged scheduled send whose submission answer names no id is a
/// queued send without a handle, not a failure: the receipt says it was
/// scheduled, and the Sent copy and staging outcome of the implicit
/// `Email/set` still reach the consumer.
#[tokio::test]
async fn acknowledged_scheduled_send_with_missing_submission_id_is_scheduled_unidentified() {
    for (implicit_answer, staged) in [("applied", false), ("refused", true)] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_reply = Some("missing_submission_id");
        transport.implicit_email_state = Some("email-after-send");
        transport.implicit_answer = implicit_answer;
        let mut request = basic_send_request();
        request.scheduled =
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));

        let receipt = send_message(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            usize::MAX,
            None,
            request,
        )
        .await
        .expect("an acknowledged schedule is a queued send");

        assert!(
            matches!(
                &receipt.id,
                bifrost_types::SubmissionRef::ScheduledUnidentified(token)
                    if token.0 == pq("email-created")
            ),
            "{receipt:?}"
        );
        assert_eq!(transport.calls("EmailSubmission/set").len(), 1);
        assert!(transport.calls("Email/set")[0].get("destroy").is_none());
        // The implicit filing is reported as for any send.
        assert!(
            matches!(
                (&receipt.sent_copy, staged),
                (bifrost_types::SentCopy::Filed { .. }, false)
                    | (bifrost_types::SentCopy::NotFiled { .. }, true)
            ),
            "{receipt:?}"
        );
        match receipt.staging.as_ref() {
            Some(staging) => {
                assert!(staged, "{receipt:?}");
                assert_eq!(
                    staging.email,
                    Some(bifrost_types::ObjectId(pq("email-created")))
                );
            }
            None => assert!(!staged, "the refused filing must be staged: {receipt:?}"),
        }
    }
}

#[tokio::test]
async fn draft_create_stores_the_selected_identity_as_from() {
    let transport = SendTransport::new(false, false, false, false);
    let mail =
        crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map());
    let mut patch = bifrost_types::DraftPatch::default();
    patch.identity = Some(bifrost_types::IdentityId(pq("identity-selected")));

    let _created = draft_create(mail, patch).await.unwrap();

    let calls = transport.calls("Email/set");
    let create = calls[0]["create"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(create["from"][0]["email"], "selected@example.test");
}

#[tokio::test]
async fn scheduled_send_uses_the_selected_identity_when_from_is_absent() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = None;
    request.identity = Some(bifrost_types::IdentityId(pq("identity-selected")));
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));

    let result = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        request,
    )
    .await;

    assert!(result.is_ok());
    assert_eq!(
        transport.method_sequence(),
        vec![
            "Identity/get",
            "Mailbox/get",
            "Email/set",
            "EmailSubmission/set"
        ]
    );
    // A selected identity is read by id, never through a full listing.
    let identities = transport.calls("Identity/get");
    assert_eq!(
        identities[0]["ids"],
        serde_json::json!(["identity-selected"])
    );
    let emails = transport.calls("Email/set");
    let email_create = emails[0]["create"]
        .as_object()
        .and_then(|creates| creates.values().next())
        .expect("Email/create entry");
    assert_eq!(email_create["from"][0]["email"], "selected@example.test");
    let submissions = transport.calls("EmailSubmission/set");
    let create = &submissions[0]["create"][SUBMISSION_CREATE_ID];
    assert_eq!(
        create["envelope"]["mailFrom"]["email"],
        "selected@example.test"
    );
    assert!(create["envelope"]["mailFrom"]["parameters"]["holduntil"].is_string());
    assert_eq!(create["identityId"], "identity-selected");
}

#[tokio::test]
async fn send_writes_the_origination_date_as_sent_at_and_leaves_it_to_the_server_otherwise() {
    for (origination, expected) in [
        (
            Some(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_000_000_000)
                    + std::time::Duration::from_millis(750),
            ),
            Some("2001-09-09T01:46:40Z"),
        ),
        (None, None),
    ] {
        let transport = SendTransport::new(false, false, false, false);
        let mut request = basic_send_request();
        request.origination_date = origination;
        send_message(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            3600,
            None,
            request,
        )
        .await
        .expect("send");
        let emails = transport.calls("Email/set");
        let email_create = emails[0]["create"]
            .as_object()
            .and_then(|creates| creates.values().next())
            .expect("Email/create entry");
        assert_eq!(email_create["sentAt"].as_str(), expected);
    }
}

#[tokio::test]
async fn send_writes_a_caller_message_id_bare_and_refuses_a_bad_one_before_the_wire() {
    for (given, expected) in [
        (
            Some("<journal.7@client.test>"),
            Some("journal.7@client.test"),
        ),
        (None, None),
    ] {
        let transport = SendTransport::new(false, false, false, false);
        let mut request = basic_send_request();
        request.message_id = given.map(str::to_owned);
        send_message(
            (crate::sync::registry::Slot::from_test(
                send_account(transport.clone()),
                send_state_map(),
            ))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
            3600,
            None,
            request,
        )
        .await
        .expect("send");
        let emails = transport.calls("Email/set");
        let email_create = emails[0]["create"]
            .as_object()
            .and_then(|creates| creates.values().next())
            .expect("Email/create entry");
        match expected {
            Some(id) => assert_eq!(email_create["messageId"], serde_json::json!([id])),
            None => assert!(email_create.get("messageId").is_none()),
        }
    }
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.message_id = Some("no-at-sign".to_owned());
    let error = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        None,
        request,
    )
    .await
    .expect_err("an id without @ is refused");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert!(transport.method_sequence().is_empty());
}

#[tokio::test]
async fn send_refuses_an_out_of_range_origination_date_before_any_wire_contact() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.origination_date =
        Some(std::time::UNIX_EPOCH - std::time::Duration::from_secs(3_000_000_000));
    let error = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        None,
        request,
    )
    .await
    .expect_err("an 1874 origination date is out of RFC 5322 range");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
    ));
    assert!(transport.method_sequence().is_empty());
}

#[tokio::test]
async fn scheduled_send_does_not_guess_an_identity_when_none_is_selected() {
    // JMAP names no default identity. With two identities and no own
    // address to corroborate one, the send is refused before any write
    // rather than scheduled under whichever row the server listed first.
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = None;
    request.identity = None;
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));

    let error = super::submission::send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        Vec::new(),
        request,
    )
    .await
    .expect_err("no identity can be chosen");

    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::IdentitySelection)
    );
    assert_eq!(transport.method_sequence(), ["Identity/get"]);
}

#[tokio::test]
async fn scheduled_send_without_from_or_identity_uses_the_users_own_identity() {
    let transport = SendTransport::new(false, false, false, false);
    let mut request = basic_send_request();
    request.from = None;
    request.scheduled = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800));
    send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        None,
        request,
    )
    .await
    .expect("scheduled as the user");
    let create = &transport.calls("EmailSubmission/set")[0]["create"][SUBMISSION_CREATE_ID];
    assert_eq!(create["identityId"], "identity-primary");
    assert_eq!(
        create["envelope"]["mailFrom"]["email"],
        "identity@example.test"
    );
}

#[tokio::test]
async fn reschedule_cancels_before_creating_and_preserves_the_email() {
    let transport = SendTransport::new(false, false, false, false);
    let result = reschedule_send(
        (send_account(transport.clone()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800),
    )
    .await;

    assert_eq!(
        result.expect("replacement submission was committed"),
        bifrost_types::ScheduledSendHandle(pq("new-submission"))
    );
    assert_eq!(
        transport.method_sequence(),
        // The Email is claimed before the cancel, under a read older than
        // the one showing the row pending, and each replacement attempt has
        // a claim of its own (`schedule_claim`).
        RESCHEDULE_SEQUENCE
    );
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 2);
    assert!(sets[0]["update"]["old-submission"].is_object());
    assert!(sets[0].get("create").is_none());
    // The replacement is guarded by the state the cancel produced.
    assert_eq!(sets[1]["ifInState"], "submission-state-after");
    assert!(
        sets[1]["create"][SUBMISSION_CREATE_ID]
            .get("undoStatus")
            .is_none()
    );
    assert!(sets[1].get("update").is_none());
}

const RESCHEDULE_SEQUENCE: [&str; 12] = [
    "EmailSubmission/get",
    "Email/get",
    "EmailSubmission/get",
    "EmailSubmission/query",
    "Email/set",
    "EmailSubmission/set",
    "EmailSubmission/query",
    "Email/get",
    "Email/set",
    "EmailSubmission/set",
    "Email/get",
    "Email/set",
];

async fn reschedule_against(
    transport: &SendTransport,
) -> Result<bifrost_types::ScheduledSendHandle, AccountError> {
    reschedule_send(
        (send_account(transport.clone()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800),
    )
    .await
}

fn unrelated_submission_row() -> serde_json::Value {
    serde_json::json!({
        "id": "other-submission",
        "identityId": "identity-other",
        "emailId": "email-other",
        "envelope": {
            "mailFrom": {"email": "other@example.test", "parameters": null},
            "rcptTo": [{"email": "stranger@example.test", "parameters": null}]
        }
    })
}

#[tokio::test]
async fn reschedule_replays_the_requested_rows_identity_and_envelope() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_get = Some((
        serde_json::json!([
            {
                "id": "old-submission",
                "identityId": "identity-old",
                "emailId": "email-old",
                "undoStatus": "pending",
                "envelope": {
                    "mailFrom": {"email": "from@example.test", "parameters": {
                        "HOLDUNTIL": "2099-01-01T00:00:00Z",
                        "ENVID": "old-submission",
                        "RET": "HDRS"
                    }},
                    "rcptTo": [
                        {"email": "to@example.test", "parameters": {"NOTIFY": "FAILURE,DELAY"}},
                        {"email": "cc@example.test", "parameters": null}
                    ]
                }
            },
            unrelated_submission_row()
        ]),
        serde_json::json!([]),
    ));
    reschedule_against(&transport)
        .await
        .expect("replacement submission was committed");

    let email_gets = transport.calls("Email/get");
    assert_eq!(email_gets[0]["ids"], serde_json::json!(["email-old"]));
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 2);
    assert_eq!(
        sets[1]["create"][SUBMISSION_CREATE_ID],
        serde_json::json!({
            "identityId": "identity-old",
            "emailId": "email-old",
            "envelope": {
                "mailFrom": {"email": "from@example.test", "parameters": {
                    "RET": "HDRS",
                    "holduntil": "2100-01-01T00:00:00Z"
                }},
                "rcptTo": [
                    {"email": "to@example.test", "parameters": {"NOTIFY": "FAILURE,DELAY"}},
                    {"email": "cc@example.test", "parameters": null}
                ]
            }
        })
    );
}

#[tokio::test]
async fn reschedule_writes_nothing_unless_the_read_answers_the_requested_submission() {
    let requested = serde_json::json!({
        "id": "old-submission",
        "identityId": "identity-old",
        "emailId": "email-old",
        "undoStatus": "pending",
        "envelope": {
            "mailFrom": {"email": "from@example.test", "parameters": null},
            "rcptTo": [{"email": "to@example.test", "parameters": null}]
        }
    });
    let mut without_identity = requested.clone();
    without_identity
        .as_object_mut()
        .unwrap()
        .remove("identityId");
    let mut empty_identity = requested.clone();
    empty_identity["identityId"] = serde_json::json!("");
    let mut without_recipients = requested.clone();
    without_recipients["envelope"]["rcptTo"] = serde_json::json!([]);
    let mut already_sent = requested.clone();
    already_sent["undoStatus"] = serde_json::json!("final");
    let mut already_canceled = requested.clone();
    already_canceled["undoStatus"] = serde_json::json!("canceled");
    let mut without_status = requested.clone();
    without_status.as_object_mut().unwrap().remove("undoStatus");
    let cases = [
        (
            "already sent",
            serde_json::json!([already_sent]),
            serde_json::json!([]),
            true,
        ),
        (
            "already canceled",
            serde_json::json!([already_canceled]),
            serde_json::json!([]),
            true,
        ),
        (
            "no undoStatus",
            serde_json::json!([without_status]),
            serde_json::json!([]),
            false,
        ),
        (
            "two rows for the id",
            serde_json::json!([requested.clone(), requested.clone()]),
            serde_json::json!([]),
            false,
        ),
        (
            "unrelated only",
            serde_json::json!([unrelated_submission_row()]),
            serde_json::json!([]),
            false,
        ),
        (
            "declared missing",
            serde_json::json!([unrelated_submission_row()]),
            serde_json::json!(["old-submission"]),
            true,
        ),
        (
            "found and notFound",
            serde_json::json!([requested.clone()]),
            serde_json::json!(["old-submission"]),
            false,
        ),
        (
            "no identityId",
            serde_json::json!([without_identity]),
            serde_json::json!([]),
            false,
        ),
        (
            "empty identityId",
            serde_json::json!([empty_identity]),
            serde_json::json!([]),
            false,
        ),
        (
            "no recipients",
            serde_json::json!([without_recipients]),
            serde_json::json!([]),
            false,
        ),
    ];
    for (name, list, not_found, declared_missing) in cases {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.submission_get = Some((list, not_found));
        let error = reschedule_against(&transport).await.expect_err(name);
        assert_eq!(
            matches!(
                error.kind(),
                bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Message)
            ),
            declared_missing,
            "{name}: {error:?}"
        );
        if declared_missing {
            // The vanished object is the scheduled submission, not its Email.
            assert_eq!(
                error.scope(),
                Some(&bifrost_types::ErrorScope::Submission {
                    id: bifrost_types::ObjectId(pq("old-submission"))
                }),
                "{name}"
            );
            assert!(
                !error.permits_absence_inference(bifrost_types::ResourceKind::Message),
                "{name}: a missing submission says nothing about its Email"
            );
        }
        assert!(
            transport.calls("EmailSubmission/set").is_empty(),
            "{name}: nothing is canceled"
        );
    }
}

#[tokio::test]
async fn reschedule_does_not_create_when_cancellation_is_refused() {
    let transport = SendTransport::new(false, true, false, false);
    let result = reschedule_send(
        (send_account(transport.clone()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800),
    )
    .await;

    assert!(result.is_err());
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1, "the replacement is never created");
    assert!(sets[0].get("create").is_none());
}

#[tokio::test]
async fn a_schedule_without_its_email_is_cancel_only_not_gone() {
    let transport = SendTransport::new(false, false, false, true);
    let result = reschedule_send(
        (send_account(transport.clone()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        usize::MAX,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_800),
    )
    .await;

    // The message is still queued: a missing source is a schedule that
    // cannot move, never a send that is gone.
    let error = result.expect_err("the linked Email is gone");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::RescheduleSend),
        "{error:?}"
    );
    assert_eq!(
        error.unsupported_reason(),
        Some(bifrost_types::UnsupportedReason::RequestShape)
    );
    assert_eq!(
        error.scope(),
        Some(&bifrost_types::ErrorScope::Submission {
            id: bifrost_types::ObjectId(pq("old-submission"))
        }),
    );
    assert!(!error.permits_absence_inference(bifrost_types::ResourceKind::Message));
    assert_eq!(
        transport.method_sequence(),
        vec!["EmailSubmission/get", "Email/get"]
    );
    assert!(transport.calls("EmailSubmission/set").is_empty());
}

fn held_restore_patch(transport: &SendTransport) -> serde_json::Value {
    let updates = transport.calls("Email/set");
    let restore = updates.last().expect("restore");
    if transport.strict_state.is_none() {
        assert_eq!(restore["ifInState"], "email-state");
    }
    restore["update"]["email-old"].clone()
}

async fn cancel_held_against(
    transport: &SendTransport,
) -> Option<Result<bifrost_types::DraftRestoration, bifrost_types::AccountError>> {
    match cancel_pending(
        &send_account(transport.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        &crate::email_submission::EmailSubmissionId::new("old-submission"),
        &bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    {
        GuardedCancel::Answered(outcome) => Some(outcome),
        GuardedCancel::Unavailable(_) => None,
    }
}

/// A held cancel's transport: the held Email, which no submission but the
/// canceled one names.
fn held_cancel_transport() -> SendTransport {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.held_message_id = Some("held@example.test");
    transport
}

/// Cancelling a held schedule claims its Email first, withdraws it under the
/// EmailSubmission state of a read made after that Email read, records the
/// withdrawal and returns the draft. The claim takes the place of the digest,
/// so no step adds to the Email's keywords, and nothing rides the cancel.
#[tokio::test]
async fn cancelling_a_held_schedule_returns_its_email_to_drafts() {
    let transport = held_cancel_transport();
    cancel_scheduled_send(
        send_account(transport.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    .expect("the schedule was cancelled");
    assert_eq!(
        transport.method_sequence(),
        vec![
            "EmailSubmission/get",
            "Email/get",
            "EmailSubmission/get",
            "Email/set",
            "EmailSubmission/set",
            "Email/get",
            "Email/set",
            "Email/get",
            "EmailSubmission/query",
            "Email/set",
        ]
    );
    let cancel = &transport.calls("EmailSubmission/set")[0];
    assert_eq!(cancel["ifInState"], "submission-state");
    assert_eq!(cancel["update"]["old-submission"]["undoStatus"], "canceled");
    assert!(cancel.get("onSuccessUpdateEmail").is_none());
    let [hold, digest] = super::held_send::hold_keywords(
        "held@example.test",
        &crate::mailbox::MailboxId::new("drafts"),
    );
    let hex = digest.as_str().split('-').nth(2).unwrap();
    let writes = transport.writes_to("email-old");
    let [claim, withdrawn, restore] = &writes[..] else {
        panic!("{writes:?}");
    };
    let mut before = format!("keywords/{}", digest.as_str());
    for (write, prefix) in [(claim, "cancelling"), (withdrawn, "withdrawn")] {
        let write = write.as_object().unwrap();
        assert_eq!(write.len(), 2, "one keyword for another: {write:?}");
        assert!(write[&before].is_null());
        before = write
            .iter()
            .find(|(_, value)| **value == true)
            .unwrap()
            .0
            .clone();
        assert!(before.starts_with(&format!("keywords/$bifrost-{prefix}-")));
        assert!(before.ends_with(hex), "the hold still verifies");
    }
    assert_eq!(
        *restore,
        serde_json::json!({
            "keywords/$draft": true,
            (format!("keywords/{}", hold.as_str())): null,
            (before): null,
        })
    );
}

/// A schedule whose Email is neither held nor provably filed in Sent is
/// withdrawn under the state its read saw, and its Email keeps its place:
/// a read that cannot see the Email's mailboxes proves no Sent filing.
#[tokio::test]
async fn cancelling_a_schedule_outside_sent_leaves_its_email_in_place() {
    let transport = SendTransport::new(false, false, false, false);
    cancel_scheduled_send(
        send_account(transport.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    .expect("the schedule was cancelled");
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0]["ifInState"], "submission-state");
    assert!(sets[0].get("onSuccessUpdateEmail").is_none());
    assert!(transport.calls("Email/set").is_empty());
}

fn filed_transport() -> SendTransport {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.filed = true;
    transport
}

fn markers_of(transport: &SendTransport) -> std::collections::HashSet<String> {
    transport
        .held_markers
        .lock()
        .unwrap()
        .get("email-old")
        .cloned()
        .unwrap_or_default()
}

fn filed_withdrawing(original: &str, minted: u64) -> String {
    format!(
        "$bifrost-withdrawing-0000000000000001-{}-{minted}",
        super::schedule_claim::submission_hint(&crate::email_submission::EmailSubmissionId::new(
            original
        ))
    )
}

fn assert_returned_to_drafts(update: &serde_json::Value) {
    assert_eq!(update["mailboxIds/sent"], serde_json::Value::Null);
    assert!(update.get("mailboxIds/sent").is_some(), "{update}");
    assert_eq!(update["mailboxIds/drafts"], true);
    assert_eq!(update["keywords/$draft"], true);
}

/// An Outlook user who cancels a scheduled send finds it back in Drafts,
/// whether or not it kept a Sent copy. A filed one is returned after the
/// confirmed withdrawal by an exact-state write that moves it from Sent to
/// Drafts as an editable draft, once a fresh query shows no other
/// submission naming it. A rival keeps it where it is.
#[tokio::test]
async fn cancelling_a_filed_schedule_returns_its_email_to_drafts() {
    let transport = filed_transport();
    let receipt = cancel_scheduled_send(
        send_account(transport.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    .expect("the schedule was cancelled");
    assert_eq!(
        receipt,
        bifrost_types::CancelSendReceipt::Withdrawn(bifrost_types::DraftRestoration::Restored)
    );
    assert_eq!(
        &transport.method_sequence()[..5],
        &[
            "EmailSubmission/get",
            "Email/get",
            "EmailSubmission/get",
            "Email/set",
            "EmailSubmission/set"
        ]
    );
    let cancel = &transport.calls("EmailSubmission/set")[0];
    assert_eq!(cancel["ifInState"], "submission-state");
    assert!(cancel.get("onSuccessUpdateEmail").is_none());
    let writes = transport.calls("Email/set");
    assert_eq!(writes.len(), 3, "claim, withdrawal recorded, restore");
    assert_eq!(writes[0]["ifInState"], "email-state");
    assert_returned_to_drafts(&writes[2]["update"]["email-old"]);

    let mut rival = filed_transport();
    rival.submission_query_ids = vec!["rival-submission"];
    cancel_scheduled_send(
        send_account(rival.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    .expect("the schedule was cancelled");
    let writes = rival.writes_to("email-old");
    assert_eq!(writes.len(), 3);
    assert!(writes[2].get("keywords/$draft").is_none());
    assert!(markers_of(&rival).is_empty());
}

/// The cancel door that withdrew the very submission a reschedule's
/// withdrawing claim names takes the claim over: it restores the draft and
/// strips the claim in one exact-state write, which the reschedule's swap
/// to dispatching then loses. A claim naming another submission is not its
/// to take.
#[tokio::test]
async fn a_filed_cancel_takes_over_only_its_own_submissions_claim() {
    for (original, taken) in [("old-submission", true), ("another-submission", false)] {
        let transport = filed_transport();
        let withdrawing = filed_withdrawing(original, 1);
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            ["$bifrost-rescheduling".to_owned(), withdrawing.clone()].into(),
        );
        cancel_scheduled_send(
            send_account(transport.clone())
                .view::<crate::core::capability::Submission>()
                .unwrap(),
            bifrost_types::ScheduledSendHandle(pq("old-submission")),
        )
        .await
        .expect("the schedule was cancelled");
        let writes = transport.calls("Email/set");
        assert_eq!(writes.len(), 3 * usize::from(taken), "{original}");
        if taken {
            let update = &writes[2]["update"]["email-old"];
            assert_returned_to_drafts(update);
            assert_eq!(
                writes[0]["update"]["email-old"].get(format!("keywords/{withdrawing}")),
                Some(&serde_json::Value::Null)
            );
            assert!(update.get("keywords/$bifrost-rescheduling").is_some());
            assert!(markers_of(&transport).is_empty());
        }
    }
}

/// A filed reschedule claims its Email under the preflight's exact Email
/// state BEFORE the cancel, so no generic door can strand the message in
/// the window with no pending row; after the confirmed cancel the claim
/// moves to dispatching, and an accepted replacement ends it.
#[tokio::test]
async fn a_filed_reschedule_claims_its_email_before_cancelling() {
    let transport = filed_transport();
    assert_eq!(
        reschedule_against(&transport).await.expect("rescheduled"),
        bifrost_types::ScheduledSendHandle(pq("new-submission"))
    );
    assert_eq!(transport.method_sequence(), RESCHEDULE_SEQUENCE);
    let writes = transport.calls("Email/set");
    assert_eq!(writes[0]["ifInState"], "email-state");
    let claim = writes[0]["update"]["email-old"].as_object().unwrap();
    assert_eq!(claim.len(), 2);
    assert_eq!(claim["keywords/$bifrost-rescheduling"], true);
    let withdrawing = claim
        .keys()
        .find(|path| path.starts_with("keywords/$bifrost-withdrawing-"))
        .expect("withdrawing marker");
    let hint = super::schedule_claim::submission_hint(
        &crate::email_submission::EmailSubmissionId::new("old-submission"),
    );
    assert!(withdrawing.contains(&format!("-{hint}-")), "{withdrawing}");
    let swap = writes[1]["update"]["email-old"].as_object().unwrap();
    assert!(swap[withdrawing].is_null());
    let dispatching = swap
        .iter()
        .find(|(path, value)| path.starts_with("keywords/$bifrost-dispatching-") && **value == true)
        .expect("dispatching marker")
        .0;
    let submissions = transport.calls("EmailSubmission/set");
    assert!(submissions[0].get("onSuccessUpdateEmail").is_none());
    // Never a patch riding the create: delayed past a takeover it would take
    // the fixed keyword off the newer claim, which nothing could then find.
    assert!(submissions[1].get("onSuccessUpdateEmail").is_none());
    let release = writes[2]["update"]["email-old"].as_object().unwrap();
    assert!(release[dispatching].is_null());
    assert!(release["keywords/$bifrost-rescheduling"].is_null());
    assert!(markers_of(&transport).is_empty());
}

/// A filed reschedule whose cancel was refused while the original still
/// reads pending releases its claim: the send stays queued and the doors
/// and later reschedules are free again.
#[tokio::test]
async fn a_filed_reschedule_whose_cancel_was_refused_releases_its_claim() {
    let mut transport = filed_transport();
    transport.fail_cancel = true;
    reschedule_against(&transport)
        .await
        .expect_err("the cancel was refused");
    assert_eq!(transport.calls("EmailSubmission/set").len(), 1);
    assert!(markers_of(&transport).is_empty());
}

/// A filed reschedule whose replacement was proven refused, with no rival
/// on its last attempt, returns the withdrawn Email to Drafts and drops its
/// claim. One that found a rival only releases its claim: the rival's own
/// pending row fences the doors, and the message is not offered as a draft.
#[tokio::test]
async fn a_filed_reschedule_refused_after_its_cancel_returns_the_email_to_drafts() {
    let mut transport = filed_transport();
    transport.fail_submission = true;
    reschedule_against(&transport)
        .await
        .expect_err("the replacement was refused");
    let writes = transport.calls("Email/set");
    assert_returned_to_drafts(&writes.last().unwrap()["update"]["email-old"]);
    assert!(markers_of(&transport).is_empty());

    let mut rival = filed_transport();
    rival.submission_query_ids = vec!["rival-submission"];
    reschedule_against(&rival)
        .await
        .expect_err("another submission holds the Email");
    let release = rival.calls("Email/set");
    let update = &release.last().unwrap()["update"]["email-old"];
    assert!(update.get("keywords/$draft").is_none(), "{update}");
    assert!(markers_of(&rival).is_empty());
}

/// Recovery acts on an expired withdrawing claim only once the original
/// submission, found by its hint on a complete page, is settled: final
/// releases the claim. A pending original or a fresh claim is left to its
/// worker.
#[tokio::test]
async fn filed_recovery_releases_only_a_settled_expired_claim() {
    let pending_row = |status: &str| {
        serde_json::json!([{
            "id": "old-submission",
            "emailId": "email-old",
            "undoStatus": status,
        }])
    };
    for (status, minted, released) in [
        ("final", 1, true),
        ("pending", 1, false),
        ("final", u64::MAX / 2, false),
    ] {
        let mut transport = filed_transport();
        transport.stagings = vec!["email-old".into()];
        transport.submission_query_ids = vec!["old-submission"];
        transport.submission_query_total = true;
        transport.submission_get = Some((pending_row(status), serde_json::json!([])));
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            [
                "$bifrost-rescheduling".to_owned(),
                filed_withdrawing("old-submission", minted),
            ]
            .into(),
        );
        sweep_filed(&transport).await;
        assert_eq!(
            markers_of(&transport).is_empty(),
            released,
            "{status} {minted}"
        );
        if released {
            let update = &transport.calls("Email/set")[0]["update"]["email-old"];
            assert!(update.get("keywords/$draft").is_none());
        }
    }
}

#[tokio::test]
async fn filed_cancel_intent_recovers_after_withdrawal_and_restart() {
    let mut transport = filed_transport();
    transport.omit_cancel = true;
    cancel_scheduled_send(
        send_account(transport.clone())
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
    )
    .await
    .expect_err("the withdrawal answer was lost");
    assert_eq!(
        transport.calls("Email/set").len(),
        1,
        "only the intent landed"
    );
    assert!(
        markers_of(&transport)
            .iter()
            .any(|marker| marker.starts_with("$bifrost-cancelling-"))
    );

    transport.stagings = vec!["email-old".into()];
    transport.submission_query_ids = vec!["old-submission"];
    transport.submission_query_total = true;
    transport.submission_get = Some((
        serde_json::json!([{
            "id": "old-submission", "emailId": "email-old", "undoStatus": "canceled"
        }]),
        serde_json::json!([]),
    ));
    // Only the original lookup should see the canceled row. The
    // pending-or-final restore query is filtered by the server.
    sweep_filed(&transport).await;
    let writes = transport.calls("Email/set");
    assert_eq!(writes.len(), 3);
    assert_returned_to_drafts(&writes[2]["update"]["email-old"]);
    assert!(markers_of(&transport).is_empty());
}

#[tokio::test]
async fn abandoning_a_filed_withdrawal_retires_the_source_before_detaching() {
    let [_, (_, mut transport)] = payloads_beside_their_draft();
    transport.write_refused = vec!["source-draft"];
    assert_eq!(
        cancel_held_against(&transport).await.unwrap().unwrap(),
        bifrost_types::DraftRestoration::Unconfirmed
    );
    assert_withdrawn(&transport, "filed");
    let id = EmailId::new("email-old");
    let mail = send_account(transport.clone());
    super::schedule_claim::abandon(None, &mail, &id)
        .await
        .expect_err("a refused retirement must preserve the link");
    assert_withdrawn(&transport, "filed");

    transport.write_refused.clear();
    transport.requests.lock().unwrap().clear();
    let mail = send_account(transport.clone());
    assert_eq!(
        super::schedule_claim::abandon(None, &mail, &id)
            .await
            .unwrap(),
        bifrost_types::AbandonedClaim::Released
    );
    assert_eq!(transport.writes_to("source-draft"), ["destroy"]);
    assert!(markers_of(&transport).is_empty());
    assert!(
        transport.writes_to("email-old")[0]
            .get("keywords/$draft")
            .is_none()
    );
}

#[tokio::test]
async fn explicit_filed_abandonment_releases_unresolved_reschedule_claims() {
    for marker in [
        "$bifrost-dispatching-0000000000000001".to_owned(),
        filed_withdrawing("purged-submission", 1),
    ] {
        let transport = filed_transport();
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            ["$bifrost-rescheduling".to_owned(), marker].into(),
        );
        let mail = send_account(transport.clone());
        let id = crate::email::EmailId::new("email-old");
        assert_eq!(
            super::schedule_claim::abandon(None, &mail, &id)
                .await
                .unwrap(),
            bifrost_types::AbandonedClaim::Released
        );
        assert!(markers_of(&transport).is_empty());
        assert!(transport.calls("EmailSubmission/set").is_empty());
        let writes = transport.calls("Email/set");
        assert_eq!(writes[0]["ifInState"], "email-state");
        assert_eq!(
            writes[0]["update"]["email-old"].as_object().unwrap().len(),
            2
        );
    }
}

/// A held schedule moves like any other: the same Email is resubmitted at
/// the new time and stays held.
#[tokio::test]
async fn a_held_schedule_is_rescheduled_and_stays_held() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.held_message_id = Some("held@example.test");
    assert_eq!(
        reschedule_against(&transport).await.expect("rescheduled"),
        bifrost_types::ScheduledSendHandle(pq("new-submission"))
    );
    assert_eq!(
        transport.calls("EmailSubmission/set")[1]["create"][SUBMISSION_CREATE_ID]["emailId"],
        "email-old"
    );
    let submissions = transport.calls("EmailSubmission/set");
    assert!(
        submissions
            .iter()
            .all(|set| set.get("onSuccessUpdateEmail").is_none())
    );
    assert_eq!(transport.method_sequence(), RESCHEDULE_SEQUENCE);
    // Each claim takes the place of the one before, the digest included, and
    // the last write gives the digest back with the replacement as carrier.
    let first = super::held_send::hold_keywords(
        "held@example.test",
        &crate::mailbox::MailboxId::new("drafts"),
    )[1]
    .as_str()
    .to_owned();
    let digest = format!(
        "{}-{}",
        first,
        super::schedule_claim::submission_hint(&crate::email_submission::EmailSubmissionId::new(
            "new-submission"
        ))
    );
    let mut before = format!("keywords/{first}");
    for (write, after) in transport.writes_to("email-old").iter().zip([
        "$bifrost-withdrawing-",
        "$bifrost-dispatching-",
        digest.as_str(),
    ]) {
        let write = write.as_object().unwrap();
        assert_eq!(write.len(), 2);
        assert!(write[&before].is_null());
        before = write
            .iter()
            .find(|(_, value)| **value == true)
            .unwrap()
            .0
            .clone();
        assert!(before.starts_with(&format!("keywords/{after}")), "{before}");
    }
}

#[tokio::test]
async fn held_intent_preflight_keeps_the_original_schedule() {
    for marker in [
        "$bifrost-withdrawn-conflict",
        "$bifrost-dispatching-conflict",
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport
            .held_markers
            .lock()
            .unwrap()
            .insert("email-old".into(), [marker.to_owned()].into());
        let error = reschedule_against(&transport)
            .await
            .expect_err("conflicting intent");
        assert!(error.partial_commit().is_none());
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

/// A read dropped between the cancel and the replacement is no uncertain
/// send: the message goes back to Drafts and the error records the cancel.
#[tokio::test]
async fn a_lookup_lost_after_the_cancel_returns_the_email() {
    for lost in [1, 2] {
        let mut transport = held_cancel_transport();
        transport.queries_lost = Arc::new(std::sync::atomic::AtomicUsize::new(lost));
        let error = reschedule_against(&transport)
            .await
            .expect_err("the rival query was lost");
        let record = error.partial_commit().expect("the cancel committed");
        assert_eq!(record.primary().effect, None);
        assert_eq!(record.steps()[0].effect(), Some(StepEffect::Cancelled));
        if lost == 1 {
            assert_eq!(held_restore_patch(&transport)["keywords/$draft"], true);
            assert!(markers_of(&transport).is_empty());
        } else {
            // The restore asks again. Unanswered, the withdrawal is recorded.
            assert_withdrawn(&transport, "both lost");
        }
    }
}

/// The claim of a replacement attempt is decided by reading back when its
/// answer is lost, and one lost to somebody else sends nothing.
#[tokio::test]
async fn a_dispatching_claim_needs_proof_before_anything_is_sent() {
    for (claim, replaced) in [
        ("applied", true),
        ("lost-answer", true),
        ("lost-unapplied", false),
        ("lost-race", false),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport.claim_reply = claim;
        let result = reschedule_against(&transport).await;
        assert_eq!(result.is_ok(), replaced, "{claim}: {result:?}");
        assert_eq!(
            transport.calls("EmailSubmission/set").len(),
            if replaced { 2 } else { 1 }
        );
        if let Err(error) = result {
            assert_eq!(
                error.partial_commit().unwrap().steps()[0].effect(),
                Some(StepEffect::Cancelled)
            );
        }
    }
}

/// The schedule must still read pending AFTER the Email the claim is
/// installed under was read. Otherwise the claim could overwrite that of a
/// reschedule that canceled the submission in between, and recovery would
/// restore an Email that reschedule is about to submit.
#[tokio::test]
async fn a_claim_is_not_installed_on_a_schedule_withdrawn_meanwhile() {
    for reschedule in [true, false] {
        let mut transport = held_cancel_transport();
        transport.row_statuses = Arc::new(std::sync::Mutex::new(["pending", "canceled"].into()));
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            ["$bifrost-dispatching-0000000000000001".into()].into(),
        );
        if reschedule {
            reschedule_against(&transport)
                .await
                .expect_err("no longer scheduled");
        } else {
            assert!(cancel_held_against(&transport).await.is_none());
        }
        assert!(transport.calls("Email/set").is_empty(), "{reschedule}");
        assert_eq!(
            transport.method_sequence()[..3],
            ["EmailSubmission/get", "Email/get", "EmailSubmission/get"]
        );
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

/// An attempt that met a moved submission state is never the reason a later
/// one is trusted: each has a generation of its own, so recovery that saw a
/// submission beside one claim cannot release another's.
#[tokio::test]
async fn every_replacement_attempt_has_its_own_claim() {
    let transport = filed_transport();
    transport
        .create_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    reschedule_against(&transport).await.expect("rescheduled");
    let claimed: std::collections::HashSet<_> = transport
        .writes_to("email-old")
        .iter()
        .filter_map(|write| {
            write
                .as_object()
                .unwrap()
                .iter()
                .find(|(path, value)| {
                    path.starts_with("keywords/$bifrost-dispatching-") && **value == true
                })
                .map(|(path, _)| path.clone())
        })
        .collect();
    assert_eq!(claimed.len(), 2);
    assert!(markers_of(&transport).is_empty());
}

#[tokio::test]
async fn a_restore_that_lost_its_guard_rechecks_for_rivals() {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.held_message_id = Some("held@example.test");
    transport
        .restore_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    transport.cleanup_rival = true;
    reschedule_against(&transport)
        .await
        .expect_err("replacement refused");
    let restores = transport
        .writes_to("email-old")
        .iter()
        .filter(|write| write["keywords/$draft"] == true)
        .count();
    assert_eq!(restores, 1, "the refused one");
    assert!(markers_of(&transport).is_empty(), "the rival's hold now");
}

/// A reschedule whose own cancel landed and whose replacement was refused
/// returns the held Email to Drafts; the error still records the withdrawn
/// schedule. One that found a rival submission restores nothing.
#[tokio::test]
async fn a_held_reschedule_refused_after_its_cancel_returns_the_email_to_drafts() {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.held_message_id = Some("held@example.test");
    let error = reschedule_against(&transport)
        .await
        .expect_err("the replacement was refused");
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].effect(),
        Some(StepEffect::Cancelled)
    );
    assert_eq!(held_restore_patch(&transport)["keywords/$draft"], true);

    let mut rival = SendTransport::new(false, false, false, false);
    rival.held_message_id = Some("held@example.test");
    rival.submission_query_ids = vec!["rival-submission"];
    reschedule_against(&rival)
        .await
        .expect_err("another submission holds the Email");
    assert!(
        rival
            .writes_to("email-old")
            .iter()
            .all(|write| write.get("keywords/$draft").is_none())
    );
    assert!(markers_of(&rival).is_empty(), "an ordinary hold again");
}

/// The restore's outcome is reported beside the landed withdrawal and never
/// turns it into an error.
#[tokio::test]
async fn a_cancel_reports_what_became_of_the_draft() {
    use bifrost_types::DraftRestoration as Restore;
    let mut rival = held_cancel_transport();
    rival.submission_query_ids = vec!["rival-submission"];
    let mut unproven = held_cancel_transport();
    unproven.submission_query_limit = Some(0);
    let mut refused = held_cancel_transport();
    refused.write_refused = vec!["email-old"];
    for (name, transport, expected) in [
        ("alone", held_cancel_transport(), Restore::Restored),
        ("rival", rival, Restore::NotAttempted),
        ("unproven", unproven, Restore::Unconfirmed),
        ("refused", refused, Restore::Refused),
    ] {
        assert_eq!(
            cancel_held_against(&transport).await.unwrap().unwrap(),
            expected,
            "{name}"
        );
        let restored = transport
            .patched
            .lock()
            .unwrap()
            .get("email-old")
            .is_some_and(|patched| patched.contains_key("$draft"));
        assert_eq!(restored, expected == Restore::Restored, "{name}");
        // An unresolved rival leaves the withdrawal recorded for the sweep.
        assert_eq!(
            !markers_of(&transport).is_empty(),
            name == "unproven",
            "{name}"
        );
    }
}

/// A cancel that was refused leaves a schedule the user can still move.
#[tokio::test]
async fn a_refused_cancel_releases_its_claim() {
    for mut transport in [held_cancel_transport(), filed_transport()] {
        transport.fail_cancel = true;
        cancel_held_against(&transport)
            .await
            .unwrap()
            .expect_err("too late to cancel");
        assert_eq!(transport.writes_to("email-old").len(), 2);
        assert!(markers_of(&transport).is_empty());
    }
}

/// A cancel that took the claim of a reschedule still running, and was then
/// refused, keeps it: the cancel that reschedule already sent can still land,
/// and nothing else would say the message has to be returned. The worker it
/// was taken from can no longer touch it.
#[tokio::test]
async fn a_refused_cancel_keeps_a_claim_it_took_from_a_running_worker() {
    use super::schedule_claim::{Installed, Phase, install, read, release_unwithdrawn};
    for mut transport in [held_cancel_transport(), filed_transport()] {
        transport.strict_state = Some(Arc::default());
        let mail = send_account(transport.clone());
        let owner = mail.view::<crate::core::capability::Submission>().unwrap();
        let email = EmailId::new("email-old");
        let original = crate::email_submission::EmailSubmissionId::new("old-submission");
        let mut claims = Vec::new();
        for phase in [Phase::Withdrawing, Phase::Cancelling] {
            let seen = read(&mail, &email).await.unwrap().unwrap();
            let Ok(Installed::Claimed(claim)) = install(
                &mail,
                &seen,
                phase,
                &original,
                AccountOperation::CancelScheduledSend,
            )
            .await
            else {
                panic!("claimed");
            };
            claims.push(claim);
        }
        let taken = markers_of(&transport);
        assert!(
            taken
                .iter()
                .any(|marker| marker.starts_with("$bifrost-cancelling-"))
        );
        for claim in &claims {
            release_unwithdrawn(&owner, &mail, &email, &original, claim).await;
            assert_eq!(markers_of(&transport), taken);
        }
    }
}

/// A failed reschedule returns its Email whichever attempt failed, since no
/// attempt landed and the restore looks for a rival of its own.
#[tokio::test]
async fn a_reschedule_that_never_dispatched_returns_its_email() {
    for (fail, mismatches) in [(true, 1), (false, 9)] {
        let mut transport = SendTransport::new(fail, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport
            .create_mismatches
            .store(mismatches, std::sync::atomic::Ordering::Relaxed);
        reschedule_against(&transport)
            .await
            .expect_err("no replacement landed");
        assert_eq!(held_restore_patch(&transport)["keywords/$draft"], true);
        assert!(markers_of(&transport).is_empty());
    }
    // One that may have landed keeps the claim.
    let mut unknown = held_cancel_transport();
    unknown.submission_reply = Some("transport");
    reschedule_against(&unknown).await.expect_err("unanswered");
    assert!(
        markers_of(&unknown)
            .iter()
            .all(|marker| marker.starts_with("$bifrost-dispatching-"))
    );
    assert_eq!(markers_of(&unknown).len(), 1);
}

/// Every draft door refuses an Email carrying the hold keyword, even one
/// some writer added `$draft` to: a scheduled send is changed by cancelling
/// or rescheduling it, never edited or sent as a draft beside its schedule.
#[tokio::test]
async fn a_held_email_is_never_sent_as_a_draft() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.draft_keywords = Some(serde_json::json!({
        "$draft": true,
        "$bifrost-held": true
    }));
    let error = draft_send_against(&transport)
        .await
        .expect_err("a held Email is not a draft");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::DraftSend)
    );
    // Refused on the hold itself, before the eligibility query.
    assert_eq!(
        transport.method_sequence(),
        ["EmailSubmission/get", "Email/query", "Email/get"]
    );
}

/// A dispatching claim beside a pending schedule belongs to a replacement
/// that is settled: it is that schedule, or that schedule excludes it. The
/// cancel door takes it over, and settles it even when its own claim is
/// refused, so no cleanup the reschedule still owes can strand the message.
#[tokio::test]
async fn a_cancel_takes_over_a_settled_dispatch() {
    for filed in [true, false] {
        for refused in [false, true] {
            let mut transport = if filed {
                filed_transport()
            } else {
                held_cancel_transport()
            };
            transport.claims_refused = refused;
            transport.held_markers.lock().unwrap().insert(
                "email-old".into(),
                [
                    "$bifrost-dispatching-0000000000000001",
                    "$bifrost-rescheduling",
                ]
                .into_iter()
                .take(1 + usize::from(filed))
                .map(str::to_owned)
                .collect(),
            );
            assert_eq!(
                cancel_held_against(&transport).await.unwrap().unwrap(),
                bifrost_types::DraftRestoration::Restored,
                "filed {filed}, refused {refused}"
            );
            assert!(markers_of(&transport).is_empty());
        }
    }
}

/// The next reschedule takes over what an earlier one left behind, but not
/// one that may still be running.
#[tokio::test]
async fn a_reschedule_takes_over_only_a_claim_nobody_works_on() {
    let withdrawing = |minted| filed_withdrawing("old-submission", minted);
    for (marker, taken) in [
        (withdrawing(1), true),
        (withdrawing(u64::MAX / 2), false),
        (filed_withdrawing("another-submission", 1), false),
        ("$bifrost-dispatching-0000000000000001".to_owned(), true),
    ] {
        let transport = held_cancel_transport();
        transport
            .held_markers
            .lock()
            .unwrap()
            .insert("email-old".into(), [marker.clone()].into());
        assert_eq!(
            reschedule_against(&transport).await.is_ok(),
            taken,
            "{marker}"
        );
        assert_eq!(markers_of(&transport).is_empty(), taken, "{marker}");
    }
}

/// Recovery releases a dispatching claim once any submission names the Email
/// and leaves one with none: the replacement may have gone out and been
/// purged.
#[tokio::test]
async fn the_sweep_settles_a_dispatching_claim_only_beside_a_submission() {
    for submitted in [true, false] {
        let mut transport = held_cancel_transport();
        transport.stagings = vec!["email-old".into()];
        transport.staging_sent = submitted;
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            ["$bifrost-dispatching-0000000000000001".into()].into(),
        );
        sweep_held(&transport, &mut 0).await;
        assert_eq!(markers_of(&transport).is_empty(), submitted);
        assert!(
            transport
                .writes_to("email-old")
                .iter()
                .all(|write| write.get("keywords/$draft").is_none())
        );
    }
}

/// A held claim whose worker died between its cancel and the next write is
/// finished from the canceled submission it names.
#[tokio::test]
async fn a_held_claim_recovers_after_its_worker_died() {
    let mut transport = held_cancel_transport();
    transport.omit_cancel = true;
    cancel_held_against(&transport)
        .await
        .unwrap()
        .expect_err("the withdrawal answer was lost");
    assert_eq!(markers_of(&transport).len(), 1);
    transport.stagings = vec!["email-old".into()];
    transport.submission_query_total = true;
    transport.submission_get = Some((
        serde_json::json!([{
            "id": "old-submission", "emailId": "email-old", "undoStatus": "canceled"
        }]),
        serde_json::json!([]),
    ));
    transport.original_ids = vec!["old-submission"];
    sweep_held(&transport, &mut 0).await;
    assert_eq!(held_restore_patch(&transport)["keywords/$draft"], true);
    assert!(markers_of(&transport).is_empty());
}

#[tokio::test]
async fn held_intent_sweep_advances_past_an_unresolved_prefix() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.held_message_id = Some("held@example.test");
    transport.stagings = (0..64)
        .map(|i| format!("unresolved-{i}"))
        .chain(["email-old".into()])
        .collect();
    let marker = "$bifrost-withdrawn-0000000000000001-1";
    transport
        .held_markers
        .lock()
        .unwrap()
        .insert("email-old".into(), [marker.into()].into());
    let mut position = 0;
    sweep_held(&transport, &mut position).await;
    assert!(transport.calls("Email/set").is_empty());
    sweep_held(&transport, &mut position).await;
    let queries = transport.calls("Email/query");
    assert_eq!(queries[0]["position"], 0);
    assert_eq!(queries[1]["position"], 64);
    let restore = held_restore_patch(&transport);
    assert_eq!(restore["keywords/$draft"], true);
    assert_eq!(
        restore.get(format!("keywords/{marker}")),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(transport.calls("Email/query").len(), 2);
}

/// The engine's pass walks to the end of the list, once, from where the last
/// one stopped. A server that does not answer ends it, and the next one goes on
/// after the Email it stopped at.
#[tokio::test]
async fn a_settling_pass_walks_everything_and_goes_on_where_it_stopped() {
    use super::schedule_claim::{Walks, settle_sends};
    let mut transport = SendTransport::new(false, false, false, false);
    transport.held_message_id = Some("held@example.test");
    transport.stagings = (0..150).map(|i| format!("unresolved-{i}")).collect();
    let owners = || vec![send_account(transport.clone()).view().unwrap()];
    let visited = || {
        let mut ids: Vec<_> = transport
            .calls("EmailSubmission/query")
            .iter()
            .map(|call| call["filter"]["conditions"][0]["emailIds"][0].to_string())
            .collect();
        ids.dedup();
        ids
    };
    let walks = Arc::<tokio::sync::Mutex<Walks>>::default();
    settle_sends(owners(), Arc::clone(&walks)).await.unwrap();
    assert_eq!(visited().len(), 150);

    transport.requests.lock().unwrap().clear();
    transport
        .queries_lost
        .store(1, std::sync::atomic::Ordering::Relaxed);
    settle_sends(owners(), Arc::clone(&walks))
        .await
        .expect_err("the server did not answer");
    assert_eq!(visited().len(), 1);
    settle_sends(owners(), Arc::clone(&walks)).await.unwrap();
    let visited = visited();
    assert_ne!(visited[0], visited[1]);
    assert_eq!(visited.len(), 151, "the rest, and then the first again");
}

/// A server that asks to wait, even in a step that only reports an outcome,
/// gets no further request. A refusal of one Email does not stop the others,
/// and an owner that cannot be asked does not speak for the account.
#[tokio::test]
async fn a_settling_pass_stops_when_the_server_asks_to_wait() {
    use super::schedule_claim::settle_sends;
    let settle = |transport: &SendTransport| {
        settle_sends(
            vec![send_account(transport.clone()).view().unwrap()],
            Arc::default(),
        )
    };
    for (refusal, visited) in [("rateLimit", 1), ("forbidden", 3)] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport.held_links = source_links();
        transport.held_statuses = vec!["final"];
        transport.stagings = vec!["email-old".into(); 3];
        transport.write_refused = vec!["source-draft"];
        transport.write_refusal = refusal;
        let waits = settle(&transport).await.is_err();
        assert_eq!(waits, visited == 1, "{refusal}");
        assert_eq!(
            transport.writes_to("source-draft").len(),
            visited,
            "{refusal}"
        );
        let after = transport.method_sequence();
        assert_eq!(after.last().unwrap() == "Email/set", waits, "{refusal}");
    }
    let mut transport = SendTransport::new(false, false, false, false);
    transport.email_query_error = Some("unsupportedFilter");
    settle(&transport).await.expect("nothing to settle there");
}

#[tokio::test]
async fn the_sweep_leaves_fresh_and_conflicting_claims_and_never_restores_a_submitted_hold() {
    let old = "$bifrost-withdrawn-0000000000000001-1";
    let dispatching = "$bifrost-dispatching-0000000000000002";
    let fresh = format!("$bifrost-withdrawn-0000000000000002-{}", u64::MAX);
    for (markers, submitted) in [
        (vec![fresh.as_str()], false),
        (vec![old, dispatching], false),
        (vec![dispatching], false),
        (vec![old, "$bifrost-withdrawn-0000000000000002-1"], false),
        (vec![old], true),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport.stagings = vec!["email-old".into()];
        transport.staging_sent = submitted;
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            markers.into_iter().map(str::to_owned).collect(),
        );
        sweep_held(&transport, &mut 0).await;
        // One a submission names is that schedule's, an ordinary hold again.
        assert_eq!(markers_of(&transport).is_empty(), submitted);
        assert_eq!(transport.calls("Email/set").is_empty(), !submitted);
        assert!(
            transport
                .writes_to("email-old")
                .iter()
                .all(|write| write.get("keywords/$draft").is_none())
        );
    }
}

/// The sweep removes a held Email only once a final submission names it and
/// no pending one does, under the state of the read that verified the hold;
/// a pending or unsubmitted held Email is left alone. The rows say which it
/// is: a server can call one that waits in its queue final when it is asked
/// for a list.
#[tokio::test]
async fn the_sweep_removes_a_held_email_only_once_its_send_went_out() {
    for (statuses, destroyed) in [
        (vec!["final"], true),
        (vec!["final", "final"], false),
        (vec!["final", "pending"], false),
        (vec!["final", "queued"], false),
        (vec!["queued"], false),
        (vec!["pending"], false),
        (vec![], false),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport.stagings = vec!["email-old".into()];
        transport.held_statuses = statuses.clone();
        sweep_held(&transport, &mut 0).await;
        let sets = transport.calls("Email/set");
        assert_eq!(!sets.is_empty(), destroyed, "{statuses:?}");
        if destroyed {
            assert_eq!(sets[0]["destroy"], serde_json::json!(["email-old"]));
            assert_eq!(sets[0]["ifInState"], "email-state");
            assert_eq!(
                transport.calls("Email/query")[0]["filter"],
                serde_json::json!({"hasKeyword": super::held_send::HOLD_KEYWORD})
            );
        }
    }

    // Submitted again by another client while the rows were read, or rows
    // that say nothing.
    for (behind, unreadable) in [(true, false), (false, true)] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.held_message_id = Some("held@example.test");
        transport.stagings = vec!["email-old".into()];
        transport.held_statuses = vec!["final"];
        transport.submitted_behind = behind;
        transport.unreadable_rows = unreadable;
        sweep_held(&transport, &mut 0).await;
        assert!(transport.calls("Email/set").is_empty());
    }

    // An Email carrying the hold keyword that does not verify is never
    // destroyed, whatever its submissions say.
    let mut transport = SendTransport::new(false, false, false, false);
    transport.stagings = vec!["email-old".into()];
    transport.held_statuses = vec!["final"];
    transport.keyword_rows.insert(
        "email-old",
        serde_json::json!({
            (super::held_send::HOLD_KEYWORD): true,
            (format!("$bifrost-hold-{}", "0".repeat(64))): true,
        }),
    );
    sweep_held(&transport, &mut 0).await;
    assert!(transport.calls("Email/set").is_empty());
}

/// A held Email whose own carrier was canceled, in another client or by a
/// cancel here that could not claim it, comes back as a draft, claimed on the
/// way. One whose carrier is another submission, or not named, may have gone
/// out through one the server no longer lists, and is left: another client can
/// submit a message bifrost had sent, and cancel only that.
#[tokio::test]
async fn the_sweep_returns_a_hold_whose_own_carrier_was_canceled() {
    use super::held_send::{Carrier, digest_keyword, hold_keywords};
    let first = hold_keywords(
        "held@example.test",
        &crate::mailbox::MailboxId::new("drafts"),
    )[1]
    .as_str()
    .to_owned();
    let digest = first.split('-').nth(2).unwrap().to_owned();
    let named = |id: &str| Carrier::named(&crate::email_submission::EmailSubmissionId::new(id));
    for (carrier, listed, live, returned) in [
        (named("old-submission"), true, false, true),
        (named("old-submission"), true, true, false),
        (named("replacement"), true, false, false),
        (Carrier::Accepted, true, false, false),
        (Carrier::Unknown, true, false, false),
    ] {
        for flagged in [false, true] {
            let mut transport = held_cancel_transport();
            transport.stagings = vec!["email-old".into()];
            transport.staging_sent = live;
            transport.accepted_status = "pending";
            transport.held_statuses = if listed { vec!["canceled"] } else { vec![] };
            transport.original_ids = vec!["old-submission"];
            transport.row_statuses = Arc::new(std::sync::Mutex::new(["canceled"].into()));
            let mut keywords = serde_json::json!({"$bifrost-held": true});
            keywords[digest_keyword(&digest, &carrier).as_str()] = true.into();
            // What another client made of it does not strand it.
            if flagged {
                keywords["$draft"] = true.into();
            }
            transport.keyword_rows.insert("email-old", keywords);
            if live {
                transport.original_ids.clear();
            }
            sweep_held(&transport, &mut 0).await;
            let writes = transport.writes_to("email-old");
            let case = format!("{carrier:?}, listed {listed}, live {live}");
            assert_eq!(!writes.is_empty(), returned, "{case}");
            if returned {
                let [claim, restore] = &writes[..] else {
                    panic!("{case}: {writes:?}");
                };
                assert!(claim.as_object().unwrap().iter().any(|(path, on)| {
                    path.starts_with("keywords/$bifrost-withdrawn-") && on == true
                }));
                assert_eq!(restore["keywords/$draft"], true);
                assert!(markers_of(&transport).is_empty());
            }
        }
    }
}

/// A lost send answer left the original draft live beside the hold.
#[tokio::test]
async fn taking_back_an_accepted_hold_retires_the_replay_target_first() {
    for (lost, canceled) in [(false, false), (true, false), (false, true)] {
        let [(_, mut transport), _] = payloads_beside_their_draft();
        if canceled {
            transport.held_statuses.push("canceled");
        } else {
            transport.held_links.push(accepted_marker(None));
        }
        transport
            .destroys_lost
            .store(usize::from(lost), std::sync::atomic::Ordering::Relaxed);
        let mail = send_account(transport.clone());
        let owner = mail.view::<crate::core::capability::Submission>().unwrap();
        assert_eq!(
            super::schedule_claim::abandon(Some(&owner), &mail, &EmailId::new("email-old"))
                .await
                .unwrap(),
            bifrost_types::AbandonedClaim::ReturnedToDrafts
        );
        assert_one_draft(&transport, "abandoned");
        assert_eq!(
            transport.calls("EmailSubmission/query").len(),
            if canceled { 4 } else { 2 }
        );
        assert!(
            draft_send(
                crate::sync::registry::Slot::from_test(
                    send_account(transport.clone()),
                    send_state_map()
                )
                .view::<crate::core::capability::Submission>()
                .unwrap(),
                bifrost_types::DraftHandle(pq("source-draft")),
                None,
                None,
                3600,
            )
            .await
            .is_err()
        );
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

#[tokio::test]
async fn taking_back_a_hold_keeps_the_link_on_refusal_or_a_new_submission() {
    for rival in [false, true] {
        let [(_, mut transport), _] = payloads_beside_their_draft();
        transport.held_links.push(accepted_marker(None));
        if rival {
            transport.cleanup_rival = true;
        } else {
            transport.write_refused = vec!["source-draft"];
        }
        let mail = send_account(transport.clone());
        let owner = mail.view::<crate::core::capability::Submission>().unwrap();
        let result =
            super::schedule_claim::abandon(Some(&owner), &mail, &EmailId::new("email-old")).await;
        if rival {
            assert_eq!(result.unwrap(), bifrost_types::AbandonedClaim::Nothing);
        } else {
            result.expect_err("the replay target could not be retired");
        }
        assert_eq!(transport.writes_to("source-draft"), ["destroy"]);
        assert!(transport.writes_to("email-old").is_empty());
    }
}

/// The user can take back a held message whose send nobody can account for,
/// whatever its markers. While a submission still names it, it is that
/// send's, and loses at most the claim. A bare import and a standalone
/// marker without the hold digest give no authority over another draft.
#[tokio::test]
async fn abandoning_a_held_message_makes_it_a_draft_again() {
    use bifrost_types::AbandonedClaim;
    let dispatching = "$bifrost-dispatching-0000000000000001";
    for (markers, moved, live, expected) in [
        (
            vec![dispatching],
            false,
            false,
            AbandonedClaim::ReturnedToDrafts,
        ),
        (vec![], false, false, AbandonedClaim::ReturnedToDrafts),
        (
            vec![dispatching],
            true,
            false,
            AbandonedClaim::ReturnedToDrafts,
        ),
        (
            vec![dispatching, "$bifrost-withdrawn-conflict"],
            false,
            false,
            AbandonedClaim::ReturnedToDrafts,
        ),
        (vec![dispatching], false, true, AbandonedClaim::Released),
        (vec![], false, true, AbandonedClaim::Nothing),
    ] {
        let mut transport = held_cancel_transport();
        transport.held_links = source_links();
        transport.held_markers.lock().unwrap().insert(
            "email-old".into(),
            markers.iter().map(|marker| (*marker).to_owned()).collect(),
        );
        if moved {
            transport
                .placements
                .insert("email-old", serde_json::json!({"projects": true}));
        }
        if live {
            transport.submission_query_ids = vec!["new-submission"];
            transport.submission_query_total = true;
        }
        let mail = send_account(transport.clone());
        let owner = mail.view::<crate::core::capability::Submission>().unwrap();
        let id = EmailId::new("email-old");
        assert_eq!(
            super::schedule_claim::abandon(Some(&owner), &mail, &id)
                .await
                .unwrap(),
            expected,
            "{markers:?}"
        );
        assert!(transport.writes_to("source-draft").is_empty());
        let writes = transport.writes_to("email-old");
        match expected {
            AbandonedClaim::ReturnedToDrafts => {
                let [write] = &writes[..] else {
                    panic!("{writes:?}");
                };
                assert_eq!(write["keywords/$draft"], true);
                assert_eq!(
                    write.get("keywords/$bifrost-held"),
                    Some(&serde_json::Value::Null)
                );
                assert_eq!(write.get("mailboxIds/drafts").is_some(), moved);
                assert!(markers_of(&transport).is_empty());
            }
            AbandonedClaim::Released => {
                assert!(writes[0].get("keywords/$draft").is_none());
                assert!(markers_of(&transport).is_empty());
            }
            _ => assert!(writes.is_empty()),
        }
    }
}

/// A cancel that could not read the schedule first still stops the send, and
/// returns the message when the row read in its own request shows that this
/// cancel stopped it. A row canceled before proves nothing: a reschedule may
/// have canceled it and sent the message.
#[tokio::test]
async fn a_cancel_without_its_first_reads_returns_the_message_it_stopped() {
    use bifrost_types::{CancelSendReceipt, DraftRestoration};
    for mut transport in [held_cancel_transport(), filed_transport()] {
        for (status, expected) in [
            ("pending", DraftRestoration::Restored),
            ("canceled", DraftRestoration::NotAttempted),
        ] {
            transport.requests = Arc::default();
            transport.patched = Arc::default();
            transport.held_markers = Arc::default();
            // The first read has no status anybody could act on.
            transport.row_statuses = Arc::new(std::sync::Mutex::new(["unreadable", status].into()));
            let receipt = cancel_scheduled_send(
                send_account(transport.clone()).view().unwrap(),
                bifrost_types::ScheduledSendHandle(pq("old-submission")),
            )
            .await
            .expect("stopped");
            assert_eq!(receipt, CancelSendReceipt::Withdrawn(expected));
            let cancel = &transport.calls("EmailSubmission/set")[0];
            assert!(cancel["ifInState"].is_null(), "stopping depends on nothing");
            let restored = transport
                .writes_to("email-old")
                .iter()
                .any(|write| write["keywords/$draft"] == true);
            assert_eq!(restored, expected == DraftRestoration::Restored);
            assert!(markers_of(&transport).is_empty());
        }
    }
}

/// A claim installed before the hold patch of the submission ran stands
/// beside the hold. It is still the claim of its worker, not a conflict that
/// strands the message.
#[tokio::test]
async fn a_claim_the_hold_patch_overtook_is_still_a_claim() {
    let transport = held_cancel_transport();
    transport.held_markers.lock().unwrap().insert(
        "email-old".into(),
        [
            "$bifrost-rescheduling".to_owned(),
            filed_withdrawing("old-submission", 1),
        ]
        .into(),
    );
    assert_eq!(
        cancel_held_against(&transport).await.unwrap().unwrap(),
        bifrost_types::DraftRestoration::Restored
    );
    assert!(markers_of(&transport).is_empty());
}

/// A preflight read wrote nothing, so an unusable answer to it retries
/// even though the reschedule as a whole is not idempotent.
#[tokio::test]
async fn an_unusable_reschedule_preflight_read_retries() {
    let row = serde_json::json!({
        "id": "old-submission",
        "identityId": "identity-old",
        "emailId": "email-old",
        "undoStatus": "pending",
        "envelope": {
            "mailFrom": {"email": "from@example.test", "parameters": null},
            "rcptTo": [{"email": "to@example.test", "parameters": null}]
        }
    });
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_get = Some((serde_json::json!([row.clone(), row]), serde_json::json!([])));
    let error = reschedule_against(&transport)
        .await
        .expect_err("two rows answer nothing");
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Retry(_)),
        "{error:?}"
    );
    assert!(transport.calls("EmailSubmission/set").is_empty());
}

fn racing(concurrent: &'static str) -> SendTransport {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.race = Some(Arc::new(std::sync::Mutex::new(SubmissionRace {
        status: "pending",
        state: "submission-state",
        concurrent: Some(concurrent),
    })));
    transport
}

/// Two reschedules of one send read the same pending row. The other one
/// cancels first, so this one's guarded cancel answers `stateMismatch`; its
/// fresh read sees `canceled` and it refuses instead of creating a second
/// replacement that would send the message twice.
#[tokio::test]
async fn a_reschedule_that_loses_the_race_creates_no_second_replacement() {
    let transport = racing("canceled");
    let error = reschedule_against(&transport)
        .await
        .expect_err("the other reschedule owns the replacement");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Message)
    ));
    // The old submission is canceled, the Email and its replacement live on.
    assert!(!error.permits_absence_inference(bifrost_types::ResourceKind::Message));
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1, "one guarded cancel, no create: {sets:?}");
    assert_eq!(sets[0]["ifInState"], "submission-state");
    assert!(sets[0].get("create").is_none());
    // The stateMismatch is answered by a fresh read (the claim-release
    // check of this filed Email) and the restarted preflight.
    assert_eq!(transport.calls("EmailSubmission/get").len(), 4);
    // Withdrawn by someone else: the claim is not released, it is left for
    // the canceller or recovery.
    assert_eq!(markers_of(&transport).len(), 2);
}

/// Unrelated submission traffic also moves the state. The fresh read finds
/// the schedule still pending and the second guarded cancel goes through.
#[tokio::test]
async fn a_reschedule_retries_its_cancel_after_unrelated_submission_churn() {
    let transport = racing("pending");
    assert_eq!(
        reschedule_against(&transport)
            .await
            .expect("the schedule moves"),
        bifrost_types::ScheduledSendHandle(pq("new-submission"))
    );
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 3, "mismatched cancel, cancel, create");
    assert_eq!(sets[0]["ifInState"], "submission-state");
    assert_eq!(sets[1]["ifInState"], "submission-state-moved");
    assert!(sets[2]["create"].is_object());
}

/// The replacement is only refused for a rival this read can see: the
/// cancel's error record carries the committed cancel and an unapplied
/// replacement, and nothing is submitted over the rival.
fn assert_rival_refusal(error: &AccountError) {
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Request(
            bifrost_types::RequestErrorKind::PreconditionFailed
        )
    );
    assert!(error.recovery().is_terminal());
    let record = error.partial_commit().expect("the cancel committed");
    assert_eq!(record.primary().effect, Some(StepEffect::Submitted));
    assert_eq!(record.primary().application, Application::NotApplied);
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Cancelled));
}

/// An older final submission can share the Email of a pending resend.
/// A shortened page must not hide it either.
#[tokio::test]
async fn rescheduling_a_resend_leaves_the_original_pending() {
    for ids in [
        vec!["old-submission", "earlier-final"],
        vec!["old-submission"],
    ] {
        let mut transport = filed_transport();
        transport.before_cancel = (ids, 2);
        transport.submission_query_ids = vec!["earlier-final"];
        let error = reschedule_against(&transport)
            .await
            .expect_err("ambiguous resend");
        assert!(error.partial_commit().is_none());
        assert!(transport.calls("Email/set").is_empty());
        assert!(transport.calls("EmailSubmission/set").is_empty());
    }
}

/// A send of the same Email that lands once the old submission is canceled
/// (a `draft_send` whose `$draft` survived) holds the message: the
/// replacement would send it a second time, so it is not created.
#[tokio::test]
async fn a_reschedule_does_not_replace_over_a_send_that_landed_after_its_cancel() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_query_ids = vec!["rival-submission"];
    let error = reschedule_against(&transport)
        .await
        .expect_err("the Email is already submitted");
    assert_rival_refusal(&error);
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 1, "the cancel only");
    assert!(sets[0]["update"].is_object());
}

/// A rival landing between the replacement's query and its create moves the
/// state; the mismatch re-runs the query, which finds it.
#[tokio::test]
async fn a_rival_send_racing_the_replacement_create_is_found_on_the_retry() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.create_mismatches = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    transport.mismatch_is_rival_send = true;
    let error = reschedule_against(&transport)
        .await
        .expect_err("the rival holds the Email");
    assert_rival_refusal(&error);
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 2, "cancel, mismatched create");
    // The one after both attempts' own decides that the Email stays.
    // Also check for rivals before the cancel.
    assert_eq!(transport.calls("EmailSubmission/query").len(), 4);
}

/// A guarded create answered `stateMismatch` while `createdIds` lists the
/// submission may have queued it, so neither door retries into a second
/// submission: the result is uncertain. A reschedule replacement answered
/// with no id takes its handle from the map.
#[tokio::test]
async fn a_mismatch_beside_a_listed_submission_is_not_retried() {
    let transport = SendTransport::new(false, false, false, false);
    transport
        .create_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let mut transport = transport;
    transport.created_ids_reply = Some(r#"{"submit0":"new-submission"}"#);
    let error = draft_send_against(&transport)
        .await
        .expect_err("a possibly queued send is not a success");
    assert_eq!(transport.calls("EmailSubmission/set").len(), 1);
    assert_eq!(
        error
            .partial_commit()
            .expect("an uncertain submission")
            .primary()
            .application,
        Application::Uncertain
    );

    let mut transport = SendTransport::new(false, false, false, false);
    transport
        .create_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    transport.created_ids_reply = Some(r#"{"submit0":"new-submission"}"#);
    let error = reschedule_against(&transport)
        .await
        .expect_err("a possibly queued replacement is not a success");
    assert_eq!(
        transport.calls("EmailSubmission/set").len(),
        2,
        "cancel and one create"
    );
    assert_eq!(
        error
            .partial_commit()
            .expect("the cancel is recorded")
            .primary()
            .application,
        Application::Uncertain
    );

    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("missing_submission_id");
    transport.created_ids_reply = Some(r#"{"submit0":"listed-submission"}"#);
    assert_eq!(
        reschedule_against(&transport)
            .await
            .expect("the schedule moves"),
        bifrost_types::ScheduledSendHandle(pq("listed-submission"))
    );
}

/// Unrelated submission traffic after the cancel moves the state too: the
/// fresh read and query find no rival, and the replacement goes through
/// under the fresh state.
#[tokio::test]
async fn a_reschedule_replacement_retries_after_unrelated_churn() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submitted_since = true;
    transport
        .create_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        reschedule_against(&transport)
            .await
            .expect("the schedule moves"),
        bifrost_types::ScheduledSendHandle(pq("new-submission"))
    );
    let sets = transport.calls("EmailSubmission/set");
    assert_eq!(sets.len(), 3, "cancel, mismatched create, create");
    assert_eq!(sets[1]["ifInState"], "submission-state-after");
    assert_eq!(sets[2]["ifInState"], "submission-state-moved");
    assert!(sets[2]["create"].is_object());
}

#[derive(Clone)]
struct DeleteThreadTransport {
    calls: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    fail_set_number: Option<usize>,
    omit_new_state: bool,
    partial_set: bool,
    refuse_set_number: Option<usize>,
    held: Option<(&'static str, usize)>,
}

impl DeleteThreadTransport {
    fn new() -> Self {
        Self {
            calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_set_number: None,
            omit_new_state: false,
            partial_set: false,
            refuse_set_number: None,
            held: None,
        }
    }

    fn failing_on_set(number: usize) -> Self {
        Self {
            fail_set_number: Some(number),
            ..Self::new()
        }
    }

    fn calls(&self) -> Vec<serde_json::Value> {
        self.calls.lock().expect("calls").clone()
    }
}

// A double's `expect` asserts what the client sent; it is not an error path.
#[allow(clippy::unwrap_in_result)]
impl crate::test_wire::ServerDouble for DeleteThreadTransport {
    fn api_request(
        &self,
        _url: &str,
        body: Vec<u8>,
    ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
        let request: serde_json::Value = serde_json::from_slice(&body).expect("request json");
        let call = request["methodCalls"][0].clone();
        self.calls.lock().expect("calls").push(call.clone());
        let method = call[0].as_str().expect("method name").to_string();
        if method == "Email/set"
            && self.fail_set_number
                == Some(
                    self.calls
                        .lock()
                        .expect("calls")
                        .iter()
                        .filter(|call| call[0] == "Email/set")
                        .count(),
                )
        {
            return Err(crate::test_wire::Refused::new(
                "second Email/set batch failed",
            ));
        }
        if method == "Email/set"
            && self.refuse_set_number
                == Some(
                    self.calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|c| c[0] == "Email/set")
                        .count(),
                )
        {
            return Ok(Bytes::from(serde_json::json!({"sessionState":"session-1","methodResponses":[["error",{"type":"serverUnavailable"},call[2]]]}).to_string()));
        }
        let call_id = call[2].clone();
        let account_id = call[1]["accountId"].clone();
        let arguments = match method.as_str() {
            "Mailbox/get" => serde_json::json!({
                "accountId": account_id,
                "state": "mailbox-state",
                "list": [{ "id": "trash-id", "name": "Trash", "role": "trash" }],
                "notFound": []
            }),
            "Thread/get" => serde_json::json!({
                "accountId": account_id,
                "state": "thread-state",
                "list": [{
                    "id": "thread-1",
                    "emailIds": ["trash-copy-1", "sent-copy", "trash-copy-2", "inbox-copy", "trash-copy-3"]
                }],
                "notFound": []
            }),
            "Email/get" => {
                let sets = self
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c[0] == "Email/set")
                    .count();
                let list: Vec<_> = call[1]["ids"].as_array().unwrap().iter().map(|id| {
                    let native = id.as_str().unwrap();
                    let mailbox = match native {
                        "sent-copy" => "sent-id",
                        "inbox-copy" => "inbox-id",
                        _ => "trash-id",
                    };
                    let keywords = if self.held.is_some_and(|(held, after)| native == held && sets >= after) {
                        serde_json::json!({"$bifrost-held": true, "$draft": true})
                    } else {
                        serde_json::json!({})
                    };
                    serde_json::json!({"id": id, "keywords": keywords, "mailboxIds": {mailbox: true}})
                }).collect();
                serde_json::json!({
                    "accountId": account_id,
                    "state": match sets { 0 => "email-state", 1 => "email-next", _ => "email-final" },
                    "list": list,
                    "notFound": []
                })
            }
            "Email/set" => {
                let set_number = self
                    .calls
                    .lock()
                    .expect("calls")
                    .iter()
                    .filter(|call| call[0] == "Email/set")
                    .count();
                let prior = call[1]["ifInState"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| match set_number {
                        1 => "email-state".to_string(),
                        2 => "email-next".to_string(),
                        _ => "email-final".to_string(),
                    });
                let next = match set_number {
                    1 => "email-next".to_string(),
                    2 => "email-final".to_string(),
                    _ => format!("email-final-{set_number}"),
                };
                let mut result = serde_json::json!({
                    "accountId": account_id,
                    "oldState": prior,
                    "newState": next,
                });
                if self.omit_new_state {
                    result.as_object_mut().unwrap().remove("newState");
                }
                if let Some(destroyed) = call[1].get("destroy") {
                    result["destroyed"] = destroyed.clone();
                    result["notDestroyed"] = serde_json::json!({});
                } else {
                    let updates = call[1]["update"]
                        .as_object()
                        .expect("Email/set update object");
                    result["updated"] = serde_json::Value::Object(
                        updates
                            .keys()
                            .map(|id| (id.clone(), serde_json::json!({})))
                            .collect(),
                    );
                    result["notUpdated"] = serde_json::json!({});
                    if self.partial_set {
                        let first = call[1]["update"]
                            .as_object()
                            .unwrap()
                            .keys()
                            .next()
                            .unwrap();
                        result["updated"].as_object_mut().unwrap().remove(first);
                        result["notUpdated"] = serde_json::json!({first:{"type":"forbidden"}});
                    }
                }
                result
            }
            other => panic!("unexpected method {other}"),
        };
        let response = serde_json::json!({
            "sessionState": "session-1",
            "methodResponses": [[method, arguments, call_id]]
        });
        Ok(bytes::Bytes::from(response.to_string()))
    }
}

async fn check_held_thread_door(door: &str) {
    let transport = DeleteThreadTransport {
        held: Some(("trash-copy-1", 0)),
        ..DeleteThreadTransport::new()
    };
    let mail = partial_chunk_account(transport.clone(), 50);
    let thread = ThreadId(pq("thread-1"));
    let container = ContainerId(pq("archive"));
    let result = match door {
        "add" => add_to_container(mail, MutationTarget::Thread(thread), container).await,
        "remove" => remove_from_container(mail, MutationTarget::Thread(thread), container).await,
        "move" => move_thread(mail, thread, container, Some(ContainerId(pq("inbox-id")))).await,
        "trash" => delete_thread(mail, thread, Some(ContainerId(pq("inbox-id")))).await,
        "expunge" => delete_thread(mail, thread, Some(ContainerId(pq("trash-id")))).await,
        "draft-keyword" => {
            set_keyword(mail, MutationTarget::Thread(thread), "$DRAFT".into(), true).await
        }
        _ => unreachable!(),
    };
    let error = result.expect_err(door);
    assert!(
        matches!(
            error.kind(),
            bifrost_types::AccountErrorKind::Unsupported(_)
        ),
        "{door}: {error:?}"
    );
    assert_eq!(
        error.scope(),
        Some(&ErrorScope::Message {
            id: ObjectId(pq("trash-copy-1"))
        })
    );
    assert!(error.partial_commit().is_some(), "{door}");
    let sets: Vec<_> = transport
        .calls()
        .into_iter()
        .filter(|call| call[0] == "Email/set")
        .collect();
    assert_eq!(
        sets.len(),
        if matches!(door, "move" | "trash") {
            2
        } else {
            1
        },
        "{door}"
    );
    for set in sets {
        assert!(set[1]["ifInState"].is_string(), "{door}");
        if door == "expunge" {
            assert_eq!(
                set[1]["destroy"],
                serde_json::json!(["trash-copy-2", "trash-copy-3"])
            );
        } else {
            assert!(set[1]["update"].get("trash-copy-1").is_none(), "{door}");
            assert!(set[1]["update"].get("trash-copy-2").is_some(), "{door}");
        }
    }
}

macro_rules! held_thread_cases {
    ($($test:ident => $door:literal),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $test() {
                check_held_thread_door($door).await;
            }
        )+
    };
}

held_thread_cases! {
    held_generic_add_to_container => "add",
    held_generic_remove_from_container => "remove",
    held_generic_move_thread => "move",
    held_generic_trash_thread => "trash",
    held_generic_expunge_thread => "expunge",
    held_generic_add_draft_keyword => "draft-keyword",
}

#[tokio::test]
async fn held_thread_member_between_legs_retains_destination_progress() {
    let transport = DeleteThreadTransport {
        held: Some(("trash-copy-1", 1)),
        ..DeleteThreadTransport::new()
    };
    let mail = partial_chunk_account(transport.clone(), 50);
    let error = move_thread(
        mail,
        ThreadId(pq("thread-1")),
        ContainerId(pq("archive")),
        Some(ContainerId(pq("inbox-id"))),
    )
    .await
    .expect_err("the source removal cannot act on the newly held member");
    assert!(error.partial_commit().is_some());
    let sets: Vec<_> = transport
        .calls()
        .into_iter()
        .filter(|call| call[0] == "Email/set")
        .collect();
    assert_eq!(sets.len(), 2);
    assert!(sets[0][1]["update"]["trash-copy-1"].is_object());
    assert!(sets[1][1]["update"].get("trash-copy-1").is_none());
    assert!(sets[1][1]["update"]["trash-copy-2"].is_object());
}

#[tokio::test]
async fn deleting_a_thread_from_a_case_distinct_folder_moves_instead_of_destroying() {
    let transport = DeleteThreadTransport::new();
    let client = crate::client::Client::with_transport(
        transport.clone(),
        search_session(),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());
    delete_thread(
        crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        ThreadId(pq("thread-1")),
        Some(ContainerId(pq("TRASH-ID"))),
    )
    .await
    .expect("case-distinct folder moves to Trash");
    let calls = transport.calls();
    let sets = calls
        .iter()
        .filter(|call| call[0] == "Email/set")
        .collect::<Vec<_>>();
    assert!(!sets.is_empty());
    for set in sets {
        assert!(set[1].get("destroy").is_none());
        assert!(set[1]["update"].is_object());
    }
}

#[tokio::test]
async fn deleting_a_thread_from_trash_destroys_only_members_in_trash() {
    let transport = DeleteThreadTransport::new();
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInGet"] = serde_json::json!(2);
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"] = serde_json::json!(2);
    let client = crate::client::Client::with_transport(
        transport.clone(),
        serde_json::from_value(session).expect("session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());

    delete_thread(
        crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        ThreadId(pq("thread-1")),
        Some(ContainerId(pq("trash-id"))),
    )
    .await
    .expect("only the Trash copy is destroyed");

    let calls = transport.calls();
    let gets: Vec<_> = calls.iter().filter(|call| call[0] == "Email/get").collect();
    assert_eq!(
        gets.iter()
            .map(|get| get[1]["ids"].as_array().unwrap().len())
            .collect::<Vec<_>>(),
        [2, 2, 1]
    );
    for get in gets {
        assert_eq!(
            get[1]["properties"],
            serde_json::json!(["id", "keywords", "mailboxIds"])
        );
    }
    let sets: Vec<_> = calls.iter().filter(|call| call[0] == "Email/set").collect();
    assert_eq!(sets.len(), 3);
    for (set, (id, state)) in sets.into_iter().zip([
        ("trash-copy-1", "email-state"),
        ("trash-copy-2", "email-next"),
        ("trash-copy-3", "email-final"),
    ]) {
        assert_eq!(set[1]["destroy"], serde_json::json!([id]));
        assert_eq!(set[1]["ifInState"], state);
        assert!(set[1].get("update").is_none());
    }
}

#[tokio::test]
async fn thread_membership_patch_batches_at_the_advertised_set_limit() {
    let transport = DeleteThreadTransport::new();
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"] = serde_json::json!(2);
    let client = crate::client::Client::with_transport(
        transport.clone(),
        serde_json::from_value(session).expect("session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());
    let ids = ["M1", "M2", "M3", "M4", "M5"]
        .into_iter()
        .map(crate::email::EmailId::new)
        .collect::<Vec<_>>();

    let progress = patch_mailbox_membership_of(
        &crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        &ids,
        ContainerId(pq("target-mailbox")),
        true,
        AccountOperation::AddToContainer,
    )
    .await;
    assert!(!progress.is_failed());

    let calls: Vec<_> = transport
        .calls()
        .into_iter()
        .filter(|call| call[0] == "Email/set")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0][1]["update"].as_object().unwrap().len(), 2);
    assert_eq!(calls[1][1]["update"].as_object().unwrap().len(), 2);
    assert_eq!(calls[2][1]["update"].as_object().unwrap().len(), 1);
    assert_eq!(
        calls[0][1]["update"]["M1"]["mailboxIds/target-mailbox"],
        true
    );
}

#[tokio::test]
async fn a_later_thread_destroy_batch_failure_reports_partial_completion() {
    let transport = DeleteThreadTransport::failing_on_set(2);
    let mut session = serde_json::to_value(search_session()).expect("session serializes");
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInGet"] = serde_json::json!(2);
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"] = serde_json::json!(2);
    let client = crate::client::Client::with_transport(
        transport.clone(),
        serde_json::from_value(session).expect("session parses"),
        "https://example.test/.well-known/jmap",
    )
    .expect("client builds");
    let mail = crate::sync::registry::Slot::new(client, "primary");
    let states: StateMap = crate::sync::state_cache::seeded(std::collections::HashMap::new());

    let error = delete_thread(
        crate::sync::registry::Slot::from_test(mail.clone(), Arc::clone(&states)),
        ThreadId(pq("thread-1")),
        Some(ContainerId(pq("trash-id"))),
    )
    .await
    .expect_err("a failed later batch follows an acknowledged destroy");

    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Transport(_)
    ));
    assert!(error.recovery().is_retryable());
    assert!(!error.partial_commit().unwrap().steps().is_empty());
    assert_eq!(
        transport
            .calls()
            .iter()
            .filter(|call| call[0] == "Email/set")
            .count(),
        2
    );
}
async fn partial_send(
    reply: &'static str,
    cleanup: Option<&'static str>,
) -> (AccountError, SendTransport) {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some(reply);
    transport.cleanup_reply = cleanup;
    let error = send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .unwrap_err();
    (error, transport)
}
#[tokio::test]
async fn partial_commit_server_partial_fail_submission_retains_the_email() {
    let (error, transport) = partial_send("partial", None).await;
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().application, Application::Uncertain);
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Created));
    assert!(record.compensations().is_empty());
    assert_eq!(transport.calls("Email/set").len(), 1);
}
#[tokio::test]
async fn partial_commit_unreadable_send_envelope_requires_a_check() {
    let (error, _) = partial_send("envelope", None).await;
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Protocol(bifrost_types::ProtocolErrorKind::ParseFailed)
    ));
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Reconcile(a) if a.guidance.actions == [bifrost_types::ReconcileAction::CheckTarget,bifrost_types::ReconcileAction::ObserveOnly])
    );
}
#[tokio::test]
async fn partial_commit_dropped_send_is_in_flight() {
    let (error, _) = partial_send("transport", None).await;
    assert!(error.partial_commit().is_none());
    assert_eq!(Application::from_leaf(&error), Application::Uncertain);
    assert!(error.recovery().requires_reconciliation());
}
#[tokio::test]
async fn partial_commit_missing_submission_result_records_the_created_email() {
    let (error, _) = partial_send("missing", None).await;
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].targets(),
        &email_targets(Some(&EmailId::new(pq("email-created"))))
    );
}
#[tokio::test]
async fn partial_commit_refused_submission_cleanup_failure_is_surfaced() {
    let (error, _) = partial_send("method", Some("refused")).await;
    assert!(matches!(
        error.recovery(),
        bifrost_types::RecoveryClass::NoPermission { .. }
    ));
    assert!(matches!(
        error.partial_commit().unwrap().compensations()[0].outcome(),
        CompensationOutcome::Failed(_)
    ));
}
#[tokio::test]
async fn partial_commit_refused_submission_cleanup_unconfirmed_keeps_refusal() {
    let (error, _) = partial_send("method", Some("missing")).await;
    assert!(matches!(
        error.recovery(),
        bifrost_types::RecoveryClass::NoPermission { .. }
    ));
    assert!(matches!(
        error.partial_commit().unwrap().compensations()[0].outcome(),
        CompensationOutcome::Unconfirmed(_)
    ));
}
/// A send whose submission is refused (`notCreated`) after its Email was
/// created with an id, the one case the cleanup runs.
async fn refused_send(transport: &SendTransport) -> AccountError {
    send_message(
        (crate::sync::registry::Slot::from_test(send_account(transport.clone()), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        0,
        None,
        basic_send_request(),
    )
    .await
    .unwrap_err()
}
fn cleanup_destroys(transport: &SendTransport) -> Vec<serde_json::Value> {
    transport
        .calls("Email/set")
        .into_iter()
        .filter(|call| call.get("destroy").is_some())
        .collect()
}
#[tokio::test]
async fn a_refused_sends_cleanup_is_guarded_by_its_own_create_state() {
    let transport = SendTransport::new(true, false, false, false);
    let error = refused_send(&transport).await;
    let destroys = cleanup_destroys(&transport);
    assert_eq!(destroys.len(), 1);
    assert_eq!(destroys[0]["ifInState"], "email-created-state");
    assert!(matches!(
        error.partial_commit().unwrap().compensations()[0].outcome(),
        CompensationOutcome::Succeeded
    ));
    // The submission check ran before the destroy.
    let sequence = transport.method_sequence();
    let query = sequence
        .iter()
        .position(|method| method == "EmailSubmission/query")
        .expect("submission check");
    assert!(query < sequence.len() - 1);
}
#[tokio::test]
async fn a_refused_sends_cleanup_keeps_an_email_another_client_changed() {
    // Paged: the target is named only on the walk's second page.
    for (touched, paged) in [("updated", false), ("destroyed", false), ("updated", true)] {
        let mut transport = SendTransport::new(true, false, false, false);
        transport
            .cleanup_mismatches
            .store(1, std::sync::atomic::Ordering::Relaxed);
        transport.cleanup_touched = Some(touched);
        transport.cleanup_paged = paged;
        let error = refused_send(&transport).await;
        assert_eq!(cleanup_destroys(&transport).len(), 1, "{touched} {paged}");
        let record = error.partial_commit().unwrap();
        assert!(record.compensations().is_empty(), "{touched}");
        assert_eq!(record.steps()[0].effect(), Some(StepEffect::Created));
        assert_eq!(record.steps()[0].replay(), StepReplay::Repeatable);
    }
}
#[tokio::test]
async fn a_rival_send_after_the_first_check_still_blocks_replay() {
    // The rival lands between the first submission check and the guarded
    // destroy, either filing the Email (a change the walk names) or
    // without moving Email state the walk can attribute to it.
    for touched in [Some("updated"), None] {
        let mut transport = SendTransport::new(true, false, false, false);
        transport
            .cleanup_mismatches
            .store(1, std::sync::atomic::Ordering::Relaxed);
        transport.cleanup_touched = touched;
        transport.cleanup_rival = true;
        let error = refused_send(&transport).await;
        assert_eq!(cleanup_destroys(&transport).len(), 1, "{touched:?}");
        let record = error.partial_commit().unwrap();
        assert!(record.compensations().is_empty(), "{touched:?}");
        assert_eq!(
            record.steps()[0].replay(),
            StepReplay::Blocking,
            "{touched:?}"
        );
    }
}
#[tokio::test]
async fn a_refused_sends_cleanup_retries_past_unrelated_changes() {
    let transport = SendTransport::new(true, false, false, false);
    transport
        .cleanup_mismatches
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let error = refused_send(&transport).await;
    let destroys = cleanup_destroys(&transport);
    assert_eq!(destroys.len(), 2);
    assert_eq!(destroys[1]["ifInState"], "email-changed-state");
    assert_eq!(
        transport.calls("Email/changes")[0]["sinceState"],
        "email-created-state"
    );
    assert!(matches!(
        error.partial_commit().unwrap().compensations()[0].outcome(),
        CompensationOutcome::Succeeded
    ));
}
#[tokio::test]
async fn a_refused_sends_cleanup_keeps_an_email_another_submission_names() {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.submission_query_ids = vec!["rival-submission"];
    let error = refused_send(&transport).await;
    assert!(cleanup_destroys(&transport).is_empty());
    let record = error.partial_commit().unwrap();
    assert!(record.compensations().is_empty());
    // That submission may be sending this message: no automatic replay.
    assert_eq!(record.steps()[0].replay(), StepReplay::Blocking);
}
#[tokio::test]
async fn a_refused_sends_cleanup_keeps_the_email_when_the_check_proves_nothing() {
    // A zero-row page cannot show that no submission names the Email.
    let mut transport = SendTransport::new(true, false, false, false);
    transport.submission_query_limit = Some(0);
    let error = refused_send(&transport).await;
    assert!(cleanup_destroys(&transport).is_empty());
    assert!(error.partial_commit().unwrap().compensations().is_empty());
}
#[tokio::test]
async fn a_refused_sends_cleanup_records_nothing_for_an_email_already_gone() {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.cleanup_reply = Some("notfound");
    let error = refused_send(&transport).await;
    assert_eq!(cleanup_destroys(&transport).len(), 1);
    assert!(error.partial_commit().unwrap().compensations().is_empty());
}
#[tokio::test]
async fn partial_commit_draft_send_missing_submission_result_requires_a_check() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.submission_reply = Some("missing");
    let error = draft_send(
        (crate::sync::registry::Slot::from_test(send_account(transport), send_state_map()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        bifrost_types::DraftHandle(pq("draft")),
        None,
        None,
        0,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.partial_commit().unwrap().primary().application,
        Application::Uncertain
    );
    assert!(error.recovery().requires_reconciliation());
    assert_eq!(error.operation(), Some(AccountOperation::DraftSend));
    assert_eq!(
        error.partial_commit().unwrap().primary().targets.refs[0].scope,
        ErrorScope::Message {
            id: ObjectId(pq("draft"))
        }
    );
}
#[tokio::test]
async fn partial_commit_reschedule_refused_replacement_reports_cancellation() {
    let transport = SendTransport::new(true, false, false, false);
    let error = reschedule_send(
        (send_account(transport))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        SystemTime::now() + std::time::Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.partial_commit().unwrap().steps()[0].effect(),
        Some(StepEffect::Cancelled)
    );
    assert!(error.recovery().is_terminal());
}
/// A replacement create answered by a proven HTTP refusal (501) did not
/// land, and a gateway 502 may have: one leg classifier decides, with no
/// second status rule re-raising the refusal. The confirmed cancel is
/// committed either way.
#[tokio::test]
async fn partial_commit_reschedule_http_answer_to_the_replacement() {
    for (code, expected) in [
        (501, Application::NotApplied),
        (502, Application::Uncertain),
    ] {
        let mut transport = SendTransport::new(false, false, false, false);
        transport.create_http_status = Some(code);
        let error = reschedule_send(
            (send_account(transport))
                .view::<crate::core::capability::Submission>()
                .unwrap(),
            3600,
            bifrost_types::ScheduledSendHandle(pq("old-submission")),
            SystemTime::now() + std::time::Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        let record = error.partial_commit().expect("the cancel committed");
        assert_eq!(record.primary().effect, Some(StepEffect::Submitted));
        assert_eq!(record.primary().application, expected, "{code}");
        assert_eq!(record.steps()[0].effect(), Some(StepEffect::Cancelled));
    }
}
/// An unanswered reschedule cancel may have landed, and no replacement was
/// attempted. It carries its own record - a lone uncertain `Cancelled`
/// primary on the original submission - which reconciles by checking the
/// submission, never with the operation's dedupe-by-client-id advice.
#[tokio::test]
async fn partial_commit_reschedule_unanswered_cancel_checks_the_submission() {
    let mut transport = SendTransport::new(false, false, false, false);
    transport.omit_cancel = true;
    let error = reschedule_send(
        (send_account(transport.clone()))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        SystemTime::now() + std::time::Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport.calls("EmailSubmission/set").len(),
        1,
        "no replacement after an unanswered cancel"
    );
    let record = error.partial_commit().expect("cancel leg record");
    assert_eq!(record.primary().effect, Some(StepEffect::Cancelled));
    assert_eq!(record.primary().application, Application::Uncertain);
    assert!(record.steps().is_empty());
    assert!(matches!(
        error.recovery(),
        bifrost_types::RecoveryClass::Reconcile(a)
            if a.reason == bifrost_types::ReconcileReason::PartialCompletionSignal
                && a.guidance.actions == [bifrost_types::ReconcileAction::CheckTarget]
    ));
}
/// A replacement create whose connection was refused carries explicit
/// `Unsent` evidence. It must build (never panic) and must not be raised
/// to an uncertain submission: no dedupe, but the committed cancellation
/// still protects the operation.
#[tokio::test]
async fn partial_commit_reschedule_unsent_replacement_is_not_uncertain() {
    let mut transport = SendTransport::new(true, false, false, false);
    transport.submission_reply = Some("refused-connection");
    let error = reschedule_send(
        (send_account(transport))
            .view::<crate::core::capability::Submission>()
            .unwrap(),
        3600,
        bifrost_types::ScheduledSendHandle(pq("old-submission")),
        SystemTime::now() + std::time::Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().application, Application::NotApplied);
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Cancelled));
    assert!(
        matches!(error.recovery(), bifrost_types::RecoveryClass::Reconcile(a) if a.reason == bifrost_types::ReconcileReason::PartialCommit && a.guidance.actions == [bifrost_types::ReconcileAction::CheckTarget, bifrost_types::ReconcileAction::ObserveOnly])
    );
}
#[test]
fn shared_set_progress_qualifies_primary_committed_and_failed_targets() {
    let mut progress = SetProgress::default().with_owner("shared");
    progress.item(
        &EmailId::new("applied"),
        Ok(()),
        AccountOperation::SetKeyword,
    );
    for id in ["missing-one", "missing-two"] {
        progress.item(
            &EmailId::new(id),
            Err::<(), _>(crate::Error::IdUnanswered {
                id: id.to_owned(),
                context: crate::core::answer::AnswerContext {
                    method: "Email/set",
                    guarded: false,
                    write: true,
                },
            }),
            AccountOperation::SetKeyword,
        );
    }
    let error = progress.finish(StepEffect::Updated).unwrap_err();
    let record = error.partial_commit().unwrap();
    let target = |id| ErrorScope::Message {
        id: ObjectId(super::super::foreign::encode_object("shared", id)),
    };
    assert_eq!(
        record.primary().targets.refs[0].scope,
        target("missing-one")
    );
    assert_eq!(record.steps().len(), 2);
    assert_eq!(record.steps()[0].targets().refs[0].scope, target("applied"));
    assert_eq!(
        record.steps()[1].targets().refs[0].scope,
        target("missing-two")
    );
}

#[test]
fn absent_keyword_target_is_skipped_without_committed_write_evidence() {
    let mut progress = SetProgress::default();
    progress.item(
        &EmailId::new("gone"),
        Err::<(), _>(crate::Error::Set(
            serde_json::from_str(r#"{"type":"notFound"}"#).unwrap(),
        )),
        AccountOperation::SetKeyword,
    );
    assert!(!progress.is_failed());
    assert!(progress.committed.is_empty());
    assert!(progress.finish(StepEffect::Updated).is_ok());
}

#[tokio::test]
async fn a_fresh_read_guards_the_next_destroy_when_new_state_is_omitted() {
    let mut transport = DeleteThreadTransport::new();
    transport.omit_new_state = true;
    let mail = partial_chunk_account(transport.clone(), 2);
    let ids = ["one", "two", "three"].map(EmailId::new);
    expunge_test_targets(&mail, &ids)
        .await
        .finish(StepEffect::Deleted)
        .unwrap();
    let calls = transport.calls();
    assert_eq!(calls[2][0], "Email/get");
    assert_eq!(calls[3][1]["ifInState"], "email-next");
}
async fn expunge_test_targets(mail: &MailAccount, ids: &[EmailId]) -> SetProgress {
    apply_eligible(
        mail,
        ids,
        AccountOperation::BulkDestroy,
        Some(&crate::mailbox::MailboxId::new("trash-id")),
        |targets| crate::email::EmailSet::new().destroy(targets.iter().map(|(id, _)| id.clone())),
    )
    .await
}
fn partial_chunk_account(transport: DeleteThreadTransport, batch_size: usize) -> MailAccount {
    let mut session = serde_json::to_value(search_session()).unwrap();
    session["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"] =
        serde_json::json!(batch_size);
    let client = crate::client::Client::with_transport(
        transport,
        serde_json::from_value(session).unwrap(),
        "https://example.test/.well-known/jmap",
    )
    .unwrap();
    crate::sync::registry::Slot::new(client, "primary")
}
#[tokio::test]
async fn partial_commit_chunk_drains_successes_after_the_first_failure() {
    let mut transport = DeleteThreadTransport::new();
    transport.partial_set = true;
    let mail = partial_chunk_account(transport, 50);
    let ids: Vec<_> = ["a", "b", "c"].into_iter().map(EmailId::new).collect();
    let progress = patch_mailbox_membership_of(
        &crate::sync::registry::Slot::from_test(mail.clone(), send_state_map()),
        &ids,
        ContainerId(pq("dest")),
        true,
        AccountOperation::BulkMove,
    )
    .await;
    let error = progress.finish(StepEffect::Updated).unwrap_err();
    assert_eq!(error.partial_commit().unwrap().steps().len(), 2);
    assert_eq!(
        error.partial_commit().unwrap().steps()[1].targets(),
        &email_targets(Some(&EmailId::new(pq("c"))))
    );
}
#[tokio::test]
async fn partial_commit_first_chunk_call_failure_is_a_plain_leaf() {
    let mail = partial_chunk_account(DeleteThreadTransport::failing_on_set(1), 2);
    let progress = expunge_test_targets(&mail, &[EmailId::new("a")]).await;
    assert!(
        progress
            .finish(StepEffect::Deleted)
            .unwrap_err()
            .partial_commit()
            .is_none()
    );
}
#[tokio::test]
async fn partial_commit_guarded_thread_destroy_later_chunk_refusal_retries() {
    let mut transport = DeleteThreadTransport::new();
    transport.refuse_set_number = Some(2);
    let mail = partial_chunk_account(transport, 2);
    let progress = expunge_test_targets(&mail, &["a", "b", "c"].map(EmailId::new)).await;
    let error = progress.finish(StepEffect::Deleted).unwrap_err();
    assert!(error.recovery().is_retryable());
    assert_eq!(error.partial_commit().unwrap().steps().len(), 2);
    assert!(
        error
            .partial_commit()
            .unwrap()
            .steps()
            .iter()
            .all(|s| s.replay() == StepReplay::Repeatable)
    );
}
#[tokio::test]
async fn partial_commit_move_thread_remove_leg_failure_keeps_add_leg() {
    let mail = partial_chunk_account(DeleteThreadTransport::failing_on_set(2), 50);
    let error = move_thread(
        crate::sync::registry::Slot::from_test(mail.clone(), send_state_map()),
        ThreadId(pq("thread-1")),
        ContainerId(pq("dest")),
        Some(ContainerId(pq("source"))),
    )
    .await
    .unwrap_err();
    assert_eq!(error.partial_commit().unwrap().steps().len(), 5);
    assert!(
        error
            .partial_commit()
            .unwrap()
            .steps()
            .iter()
            .all(|s| s.effect() == Some(StepEffect::Updated))
    );
}

#[tokio::test]
async fn a_routed_write_preserves_partial_commit_identity() {
    for owner in ["primary"] {
        for membership in [false, true] {
            let id = crate::sync::foreign::encode_object(owner, "M1");
            let client = crate::client::Client::with_transport(
                OmittingSetTransport::default(),
                search_session(),
                "https://example.test/session",
            )
            .unwrap();
            let registry = crate::sync::registry::Registry::new(crate::sync::registry::Slot::new(
                client, "primary",
            ));
            let slot = registry.object(&id).cloned().expect("routed");
            let target = MutationTarget::Message(ObjectId(id.clone()));
            let result = if membership {
                add_to_container(
                    slot,
                    target,
                    ContainerId(crate::sync::foreign::encode_object(owner, "archive")),
                )
                .await
            } else {
                set_keyword(slot, target, "$seen".into(), true).await
            };
            let error = result.unwrap_err();
            let record = error
                .partial_commit()
                .expect("unanswered write retains its target");
            assert_eq!(
                record.primary().targets.refs[0].scope,
                ErrorScope::Message { id: ObjectId(id) }
            );
        }
    }
}

/// The account-level send-as route: a `JmapAccount` built the way the
/// factory builds one, over the send double, so the delegate inputs come
/// from the session (which Submission account is personal, the username)
/// rather than from a hand-built `ForeignSubmission`.
mod delegate_route {
    use super::{SendTransport, foreign_send_request};
    use crate::sync::capabilities::{self, PimSupport};
    use crate::sync::push::{PushRouting, ReconnectPolicy, WsState};
    use crate::sync::registry::{Registry, Slot};
    use bifrost_types::Account as _;
    use std::sync::Arc;

    /// `accounts` beside `primary` (personal, mail only unless listed) and
    /// `shared` (not personal, Submission): `(id, personal, submission)`.
    /// The `primary` entry may be overridden by listing it.
    fn session(
        username: &str,
        default_submission: &str,
        accounts: &[(&str, bool, bool)],
    ) -> crate::core::session::Session {
        let mut doc = serde_json::to_value(super::search_session()).expect("session serializes");
        doc["username"] = serde_json::json!(username);
        doc["capabilities"]["urn:ietf:params:jmap:submission"] = serde_json::json!({});
        doc["accounts"]["shared"]["accountCapabilities"]["urn:ietf:params:jmap:submission"] =
            serde_json::json!({"maxDelayedSend": 0});
        for (id, personal, submission) in accounts {
            let mut caps = serde_json::json!({"urn:ietf:params:jmap:mail": {}});
            if *submission {
                caps["urn:ietf:params:jmap:submission"] = serde_json::json!({"maxDelayedSend": 0});
            }
            doc["accounts"][*id] = serde_json::json!({
                "name": id, "isPersonal": personal, "isReadOnly": false,
                "accountCapabilities": caps
            });
        }
        doc["primaryAccounts"]["urn:ietf:params:jmap:submission"] =
            serde_json::json!(default_submission);
        serde_json::from_value(doc).expect("delegate session parses")
    }

    fn jmap_account(
        transport: &SendTransport,
        session: crate::core::session::Session,
        default_submission: &str,
        self_emails: Vec<String>,
    ) -> crate::sync::account::JmapAccount {
        let client = crate::client::Client::with_transport(
            transport.clone(),
            session.clone(),
            "https://example.test/.well-known/jmap",
        )
        .expect("client builds");
        let support = PimSupport {
            attachment_upload: true,
            submission: true,
            max_delayed_send: 0,
            foreign_submission: true,
            vacation: false,
            quota: false,
            sieve: false,
            contacts: false,
            calendar: false,
            shared_contacts: false,
            shared_calendar: false,
        };
        let (caps, limits) = capabilities::build(&session, support).expect("capabilities");
        let mut registry = Registry::new(Slot::from_mail(
            crate::account::Account::new(client.clone(), "primary"),
            limits,
        ));
        let mut shared = Slot::from_mail(
            crate::account::Account::new(client.clone(), "shared"),
            limits,
        );
        shared.submission = true;
        registry.insert_shared(shared);
        registry.install_submission(
            crate::account::Account::<crate::core::capability::Submission>::new(
                client.clone(),
                default_submission,
            ),
        );
        let registry = Arc::new(registry);
        let ws = WsState::new(
            false,
            ReconnectPolicy::default(),
            Arc::new(PushRouting::from_registry(Arc::clone(&registry))),
        );
        crate::sync::account::JmapAccount::new(
            client,
            registry,
            self_emails,
            caps,
            ws,
            tokio_util::sync::CancellationToken::new(),
            crate::sync::discover::LifecycleTopology {
                position: None,
                names: std::collections::HashMap::new(),
            },
        )
    }

    fn on_behalf_of_shared() -> bifrost_types::SendRequest {
        let mut request = foreign_send_request();
        request.send_as = Some(bifrost_types::SendAs::OnBehalfOf(
            bifrost_types::PrincipalId("shared".into()),
        ));
        request
    }

    fn sent_email(transport: &SendTransport) -> serde_json::Value {
        let create = &transport.calls("Email/set")[0]["create"];
        create.as_object().unwrap().values().next().unwrap().clone()
    }

    fn identity_reads(transport: &SendTransport) -> Vec<serde_json::Value> {
        transport
            .calls("Identity/get")
            .iter()
            .map(|call| call["accountId"].clone())
            .collect()
    }

    #[tokio::test]
    async fn a_shared_default_submission_account_defers_to_the_one_personal_one() {
        // The session's default Submission account is the shared mailbox; the
        // user's own is the one personal account advertising Submission, and
        // its single identity is the delegate. The opaque username names no
        // mailbox and goes nowhere near the wire.
        let mut transport = SendTransport::new(false, false, false, false);
        transport.identity_rows_for.insert(
            "me",
            serde_json::json!([{"id": "me-1", "name": "Me", "email": "Me@example.test"}]),
        );
        let account = jmap_account(
            &transport,
            session("opaque-login", "shared", &[("me", true, true)]),
            "shared",
            Vec::new(),
        );
        account
            .send_message(on_behalf_of_shared())
            .await
            .expect("on-behalf-of send succeeds");
        let email = sent_email(&transport);
        assert_eq!(email["from"][0]["email"], "identity@example.test");
        assert_eq!(email["sender"][0]["email"], "Me@example.test");
        assert_eq!(identity_reads(&transport), ["me", "shared"]);
    }

    #[tokio::test]
    async fn the_session_username_corroborates_the_personal_delegate() {
        // A personal default Submission account with two identities: only the
        // session username, which differs from every discovered address
        // (there are none), tells them apart. A lost hint refuses the send.
        let rows = serde_json::json!([
            {"id": "p-1", "name": "Dee", "email": "dee@example.test"},
            {"id": "p-2", "name": "Other", "email": "other@example.test"}
        ]);
        let mut transport = SendTransport::new(false, false, false, false);
        transport.identity_rows_for.insert("primary", rows.clone());
        let account = jmap_account(
            &transport,
            session("Dee@Example.test", "primary", &[("primary", true, true)]),
            "primary",
            Vec::new(),
        );
        account
            .send_message(on_behalf_of_shared())
            .await
            .expect("the username names one personal identity");
        let email = sent_email(&transport);
        // Spelled as the server lists it, never as the username is typed.
        assert_eq!(email["sender"][0]["email"], "dee@example.test");
        assert_eq!(identity_reads(&transport), ["primary", "shared"]);

        let mut transport = SendTransport::new(false, false, false, false);
        transport.identity_rows_for.insert("primary", rows);
        let account = jmap_account(
            &transport,
            session("opaque-login", "primary", &[("primary", true, true)]),
            "primary",
            Vec::new(),
        );
        let error = account
            .send_message(on_behalf_of_shared())
            .await
            .expect_err("two personal identities and no corroboration");
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::IdentitySelection)
        );
        assert!(transport.calls("Email/set").is_empty());
    }

    #[tokio::test]
    async fn two_personal_submission_accounts_prove_no_delegate() {
        let transport = SendTransport::new(false, false, false, false);
        let account = jmap_account(
            &transport,
            session(
                "user@example.test",
                "shared",
                &[("me", true, true), ("me-too", true, true)],
            ),
            "shared",
            Vec::new(),
        );
        let error = account
            .send_message(on_behalf_of_shared())
            .await
            .expect_err("neither personal account is provably the user's");
        assert_eq!(
            error.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::IdentitySelection)
        );
        // No personal account is read, and nothing is written.
        assert!(transport.method_sequence().is_empty());
    }

    #[tokio::test]
    async fn a_discovered_own_address_is_the_delegate_without_a_personal_read() {
        let transport = SendTransport::new(false, false, false, false);
        let account = jmap_account(
            &transport,
            session("opaque-login", "shared", &[("me", true, true)]),
            "shared",
            vec!["Found@example.test".to_string()],
        );
        account
            .send_message(on_behalf_of_shared())
            .await
            .expect("on-behalf-of send succeeds");
        assert_eq!(
            sent_email(&transport)["sender"][0]["email"],
            "Found@example.test"
        );
        assert_eq!(identity_reads(&transport), ["shared"]);
    }

    #[tokio::test]
    async fn send_as_one_shared_identity_replaces_an_uncovered_caller_from() {
        // As makes the mailbox the author: the caller's own From is not
        // covered by the mailbox's one identity, so that identity's address
        // is written as From and is the envelope sender.
        let mut transport = SendTransport::new(false, false, false, false);
        transport.identity_rows_for.insert(
            "shared",
            serde_json::json!([{"id": "team-1", "name": "Team", "email": "team@example.test"}]),
        );
        let account = jmap_account(
            &transport,
            session("user@example.test", "primary", &[("primary", true, true)]),
            "primary",
            vec!["user@example.test".to_string()],
        );
        let mut request = foreign_send_request();
        request.from = Some(bifrost_types::Address::bare("user@example.test"));
        request.send_as = Some(bifrost_types::SendAs::As(bifrost_types::PrincipalId(
            "shared".into(),
        )));
        account
            .send_message(request)
            .await
            .expect("send-as succeeds");
        let email = sent_email(&transport);
        assert_eq!(email["from"][0]["email"], "team@example.test");
        assert!(email.get("sender").is_none_or(serde_json::Value::is_null));
        let submit = &transport.calls("EmailSubmission/set")[0]["create"]["submit0"];
        assert_eq!(submit["identityId"], "team-1");
        assert_eq!(submit["envelope"]["mailFrom"]["email"], "team@example.test");
        assert_eq!(identity_reads(&transport), ["shared"]);
    }
}
