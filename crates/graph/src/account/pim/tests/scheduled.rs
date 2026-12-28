//! Cancel, reschedule and the listing over sends Exchange holds. The scripted
//! answers use the flag values, property id spellings and refusals reported
//! from live Exchange Online mailboxes.

use std::time::{Duration, SystemTime};

use bifrost_types::{
    AccountErrorKind, AccountOperation, Application, CancelSendReceipt, DraftHandle,
    DraftRestoration, ErrorScope, ResourceKind, ScheduledSendHandle, StepEffect,
};
use http::StatusCode;
use serde_json::{Value, json};

use crate::account::pim::common::graph_iso8601_utc;
use crate::account::pim::drafts::draft_send;
use crate::account::pim::scheduled::{
    cancel_scheduled_send, reschedule_send, scheduled_sends_list,
};
use crate::account::{GraphAccount, PushMode};
use crate::client::{GraphClient, RestRequest, ScriptedRestResponse};
use crate::etag::GraphETag;

const SHARED: &str = "shared@contoso.com";
const HELD: &str = "1037";
const PLAIN: &str = "1033";

fn from_now(seconds: i64) -> SystemTime {
    let now = SystemTime::now();
    let by = Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 { now - by } else { now + by }
}

fn iso(at: SystemTime) -> String {
    graph_iso8601_utc(at, AccountOperation::Send).unwrap()
}

fn message(id: &str, flags: &str, due: Option<SystemTime>) -> Value {
    let mut properties = vec![json!({"id": "Integer 0xe07", "value": flags})];
    if let Some(due) = due {
        properties.push(json!({"id": "SystemTime 0x3fef", "value": iso(due)}));
    }
    json!({
        "id": id,
        "isDraft": true,
        "parentFolderId": "drafts-id",
        "singleValueExtendedProperties": properties,
    })
}

fn ok(body: Value) -> ScriptedRestResponse {
    ScriptedRestResponse::json(StatusCode::OK, body)
}

fn trash() -> ScriptedRestResponse {
    ok(json!({"id": "trash-id"}))
}

fn copied() -> ScriptedRestResponse {
    ScriptedRestResponse::json(StatusCode::CREATED, json!({"id": "copy"}))
}

fn stamped(store: SystemTime) -> ScriptedRestResponse {
    ok(json!({"id": "copy", "lastModifiedDateTime": iso(store)}))
}

fn status(status: StatusCode) -> ScriptedRestResponse {
    ScriptedRestResponse::empty(status)
}

fn missing() -> ScriptedRestResponse {
    ScriptedRestResponse::json(
        StatusCode::NOT_FOUND,
        json!({"error": {"code": "ErrorItemNotFound", "message": "gone"}}),
    )
}

fn account(script: Vec<ScriptedRestResponse>) -> (GraphClient, GraphAccount) {
    let client = GraphClient::new("token");
    client.script_rest(script);
    let account = GraphAccount::new_for_tests_with_shared(
        client.clone(),
        PushMode::GraphSubscriptions,
        &[SHARED.into()],
    );
    (client, account)
}

fn calls(requests: &[RestRequest]) -> Vec<String> {
    requests
        .iter()
        .map(|request| {
            let url = url::Url::parse(&request.url).unwrap();
            let path = url.path().trim_start_matches("/v1.0");
            format!("{} {path}", request.method)
        })
        .collect()
}

fn handle(id: &str) -> ScheduledSendHandle {
    ScheduledSendHandle(id.into())
}

fn is_not_found(error: &bifrost_types::AccountError) -> bool {
    matches!(
        error.kind(),
        AccountErrorKind::NotFound(ResourceKind::Message)
    )
}

#[tokio::test]
async fn cancel_restores_a_draft_that_sends_at_once_and_deletes_the_held_message() {
    for owner in [None, Some(SHARED)] {
        let mut held = message("held", HELD, Some(from_now(3600)));
        held["singleValueExtendedProperties"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "SystemTime 0xf", "value": iso(from_now(3600))}));
        let (client, account) = account(vec![
            ok(held),
            trash(),
            copied(),
            ok(message("copy", PLAIN, Some(from_now(3600)))),
            stamped(SystemTime::now()),
            status(StatusCode::NO_CONTENT),
        ]);
        let id = crate::account::foreign::qualify_with_owner(owner, "held");
        account
            .etag_index
            .lock()
            .insert(id.clone(), GraphETag::from_change_key("before"));
        let receipt = cancel_scheduled_send(account.clone(), handle(&id))
            .await
            .unwrap();
        assert_eq!(
            receipt,
            CancelSendReceipt::Withdrawn(DraftRestoration::Restored)
        );
        assert_eq!(account.etag_index.lock().get(&id), None);
        let requests = client.take_rest_requests();
        let prefix = account
            .mailboxes
            .client_for_owner(owner)
            .unwrap()
            .api_path_prefix();
        assert_eq!(
            calls(&requests),
            [
                format!("GET {prefix}/messages/held"),
                format!("GET {prefix}/mailFolders/deletedItems"),
                format!("POST {prefix}/messages/held/copy"),
                format!("GET {prefix}/messages/copy"),
                format!("PATCH {prefix}/messages/copy"),
                format!("DELETE {prefix}/messages/held"),
            ]
        );
        let query: Vec<_> = url::Url::parse(&requests[0].url)
            .unwrap()
            .query_pairs()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        assert_eq!(
            query,
            [
                "$select=id,isDraft,parentFolderId",
                "$expand=singleValueExtendedProperties($filter=id eq 'Integer 0x0E07' or \
                 id eq 'SystemTime 0x3FEF' or id eq 'Integer 0x3FEB' or id eq 'Integer 0x3FEC' \
                 or id eq 'SystemTime 0x000F')",
            ]
        );
        assert_eq!(
            requests[2].body.as_ref().unwrap(),
            &json!({"destinationId": "drafts"})
        );
        // Both inherited times are moved to the past, and the lookup token of
        // the original send is replaced.
        let properties = requests[4].body.as_ref().unwrap()["singleValueExtendedProperties"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(properties.len(), 3);
        for (property, id) in [(0, "SystemTime 0x3FEF"), (2, "SystemTime 0x000F")] {
            assert_eq!(properties[property]["id"], id);
            assert_eq!(properties[property]["value"], "1970-01-01T00:00:00Z");
        }
        assert!(
            properties[1]["id"]
                .as_str()
                .unwrap()
                .ends_with("BifrostSendDraft")
        );
    }
}

/// A handle whose message is not queued may name the user's own draft or a
/// message that has gone out, and must never delete it.
#[tokio::test]
async fn a_message_that_is_not_queued_is_never_written() {
    let due = Some(from_now(3600));
    let mut sent = message("held", HELD, due);
    sent["isDraft"] = json!(false);
    for answer in [ok(message("held", PLAIN, due)), ok(sent), missing()] {
        for reschedule in [false, true] {
            let (client, account) = account(vec![answer.clone()]);
            let error = if reschedule {
                reschedule_send(account, handle("held"), from_now(7200))
                    .await
                    .unwrap_err()
            } else {
                cancel_scheduled_send(account, handle("held"))
                    .await
                    .unwrap_err()
            };
            assert!(is_not_found(&error), "{:?}", error.kind());
            assert_eq!(client.take_rest_requests().len(), 1);
        }
    }
    // A withdrawn message keeps its flag in Deleted Items.
    let mut discarded = message("held", HELD, due);
    discarded["parentFolderId"] = json!("trash-id");
    for reschedule in [false, true] {
        let (client, account) = account(vec![ok(discarded.clone()), trash()]);
        let error = if reschedule {
            reschedule_send(account, handle("held"), from_now(7200))
                .await
                .unwrap_err()
        } else {
            cancel_scheduled_send(account, handle("held"))
                .await
                .unwrap_err()
        };
        assert!(is_not_found(&error));
        assert_eq!(client.take_rest_requests().len(), 2);
    }
}

#[tokio::test]
async fn unreadable_queue_evidence_refuses_before_any_write() {
    let due = Some(from_now(3600));
    let mut no_flags = message("held", HELD, due);
    no_flags["singleValueExtendedProperties"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    for answer in [no_flags, message("other", HELD, due)] {
        let (client, account) = account(vec![ok(answer)]);
        let error = cancel_scheduled_send(account, handle("held"))
            .await
            .unwrap_err();
        assert!(matches!(error.kind(), AccountErrorKind::Protocol(_)));
        assert_eq!(client.take_rest_requests().len(), 1);
    }
}

/// Near the due time nothing may delay the deletion, and nothing proves it
/// was in time.
#[tokio::test]
async fn a_cancel_near_the_due_time_deletes_at_once_and_claims_nothing() {
    let mut unreadable = message("held", HELD, Some(from_now(3600)));
    unreadable["singleValueExtendedProperties"][1]["value"] = json!("soon");
    for state in [
        message("held", HELD, Some(from_now(30))),
        message("held", HELD, Some(from_now(-30))),
        message("held", HELD, None),
        unreadable,
    ] {
        let (client, account) = account(vec![ok(state), status(StatusCode::NO_CONTENT)]);
        assert_eq!(
            cancel_scheduled_send(account, handle("held"))
                .await
                .unwrap(),
            CancelSendReceipt::WithdrawalUnconfirmed(DraftRestoration::NotAttempted)
        );
        assert_eq!(
            calls(&client.take_rest_requests()),
            ["GET /me/messages/held", "DELETE /me/messages/held"]
        );
    }
}

#[tokio::test]
async fn a_known_trash_folder_protects_an_overdue_discarded_message() {
    let mut discarded = message("held", HELD, Some(from_now(-30)));
    discarded["parentFolderId"] = json!("trash-id");
    let (client, account) = account(vec![ok(discarded)]);
    account
        .mailboxes
        .remember_trash(None, "trash-id".into())
        .await;
    let error = cancel_scheduled_send(account, handle("held"))
        .await
        .unwrap_err();
    assert!(is_not_found(&error));
    assert_eq!(client.take_rest_requests().len(), 1);
}

/// A copy that may exist stays on record when the cancel itself fails too.
#[tokio::test]
async fn a_lost_copy_is_recorded_beside_a_failed_cancel() {
    for answer in [StatusCode::FORBIDDEN, StatusCode::NOT_IMPLEMENTED] {
        let (_, account) = account(vec![
            ok(message("held", HELD, Some(from_now(3600)))),
            trash(),
            status(StatusCode::NOT_IMPLEMENTED),
            status(answer),
        ]);
        let error = cancel_scheduled_send(account, handle("held"))
            .await
            .unwrap_err();
        let record = error.partial_commit().unwrap();
        assert_eq!(record.primary().effect, Some(StepEffect::Cancelled));
        assert_eq!(record.steps()[0].effect(), Some(StepEffect::Copied));
        assert!(!record.steps()[0].targets().complete);
    }
}

/// The local clock says an hour remains; Exchange's own says the message is
/// due now.
#[tokio::test]
async fn withdrawal_is_judged_on_the_store_clock() {
    let due = from_now(3600);
    for (store, proven) in [(from_now(0), true), (due, false)] {
        let (_, account) = account(vec![
            ok(message("held", HELD, Some(due))),
            trash(),
            copied(),
            ok(message("copy", PLAIN, Some(due))),
            stamped(store),
            status(StatusCode::NO_CONTENT),
        ]);
        let receipt = cancel_scheduled_send(account, handle("held"))
            .await
            .unwrap();
        assert_eq!(
            receipt,
            if proven {
                CancelSendReceipt::Withdrawn(DraftRestoration::Restored)
            } else {
                CancelSendReceipt::WithdrawalUnconfirmed(DraftRestoration::Restored)
            }
        );
    }
}

/// Failing to restore a draft never stops the cancel.
#[tokio::test]
async fn a_failed_copy_does_not_stop_the_cancel() {
    let due = Some(from_now(3600));
    let mut relative = message("held", HELD, due);
    relative["singleValueExtendedProperties"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "Integer 0x3feb", "value": "5"}));
    let held = || ok(message("held", HELD, due));
    let gone = || status(StatusCode::NO_CONTENT);
    for (script, restoration, last) in [
        (
            vec![ok(relative), trash(), gone()],
            DraftRestoration::Refused,
            "DELETE /me/messages/held",
        ),
        (
            vec![held(), trash(), status(StatusCode::FORBIDDEN), gone()],
            DraftRestoration::Refused,
            "DELETE /me/messages/held",
        ),
        (
            vec![held(), trash(), status(StatusCode::NOT_IMPLEMENTED), gone()],
            DraftRestoration::Unconfirmed,
            "DELETE /me/messages/held",
        ),
        // A copy that came out queued: the known send is stopped first.
        (
            vec![
                held(),
                trash(),
                copied(),
                ok(message("copy", HELD, due)),
                gone(),
                gone(),
            ],
            DraftRestoration::Refused,
            "DELETE /me/messages/copy",
        ),
        // A copy whose time could not be moved is taken away again.
        (
            vec![
                held(),
                trash(),
                copied(),
                ok(message("copy", PLAIN, due)),
                status(StatusCode::FORBIDDEN),
                gone(),
                gone(),
            ],
            DraftRestoration::Refused,
            "DELETE /me/messages/copy",
        ),
    ] {
        let count = script.len();
        let (client, account) = account(script);
        assert_eq!(
            cancel_scheduled_send(account, handle("held"))
                .await
                .unwrap(),
            CancelSendReceipt::WithdrawalUnconfirmed(restoration)
        );
        let requests = client.take_rest_requests();
        assert_eq!(requests.len(), count);
        assert_eq!(calls(&requests).last().unwrap(), last);
    }
}

/// A second queued send that cannot be removed is an error naming it, with
/// the original's deletion on record.
#[tokio::test]
async fn a_queued_copy_that_survives_is_reported() {
    let due = Some(from_now(3600));
    let (_, account) = account(vec![
        ok(message("held", HELD, due)),
        trash(),
        copied(),
        ok(message("copy", HELD, due)),
        status(StatusCode::NO_CONTENT),
        status(StatusCode::FORBIDDEN),
    ]);
    let error = cancel_scheduled_send(account, handle("held"))
        .await
        .unwrap_err();
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().effect, Some(StepEffect::Cancelled));
    assert_eq!(
        record.primary().targets.refs[0].scope,
        ErrorScope::Message { id: "copy".into() }
    );
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Deleted));
}

#[tokio::test]
async fn an_undeleted_message_decides_what_happens_to_the_copy() {
    let due = Some(from_now(7200));
    for reschedule in [false, true] {
        for (answer, kept) in [
            (missing(), false),
            (status(StatusCode::FORBIDDEN), false),
            (status(StatusCode::NOT_IMPLEMENTED), true),
        ] {
            let mut script = vec![
                ok(message("held", HELD, due)),
                trash(),
                copied(),
                ok(message("copy", PLAIN, due)),
                stamped(SystemTime::now()),
                answer,
            ];
            if !kept {
                script.push(status(StatusCode::NO_CONTENT));
            }
            let (client, account) = account(script);
            let error = if reschedule {
                reschedule_send(account, handle("held"), from_now(3600))
                    .await
                    .unwrap_err()
            } else {
                cancel_scheduled_send(account, handle("held"))
                    .await
                    .unwrap_err()
            };
            let requests = client.take_rest_requests();
            let calls = calls(&requests);
            // The replacement is never submitted.
            assert!(!calls.iter().any(|call| call.ends_with("/send")));
            if kept {
                assert_eq!(calls.last().unwrap(), "DELETE /me/messages/held");
                let record = error.partial_commit().unwrap();
                assert_eq!(record.primary().effect, Some(StepEffect::Cancelled));
                assert_eq!(record.primary().application, Application::Uncertain);
                assert_eq!(record.steps()[0].effect(), Some(StepEffect::Copied));
                assert!(record.compensations().is_empty());
            } else {
                assert_eq!(calls.last().unwrap(), "DELETE /me/messages/copy");
                assert!(error.partial_commit().is_none());
            }
        }
    }
}

#[tokio::test]
async fn reschedule_submits_a_copy_after_deleting_the_held_message() {
    let old = Some(from_now(3600));
    let new = from_now(7200);
    let (client, account) = account(vec![
        ok(message("held", HELD, old)),
        trash(),
        copied(),
        ok(message("copy", PLAIN, old)),
        stamped(SystemTime::now()),
        status(StatusCode::NO_CONTENT),
        status(StatusCode::ACCEPTED),
    ]);
    let id = crate::account::foreign::qualify_with_owner(Some(SHARED), "held");
    let rescheduled = reschedule_send(account, handle(&id), new).await.unwrap();
    assert_eq!(
        rescheduled.0,
        crate::account::foreign::qualify_with_owner(Some(SHARED), "copy")
    );
    let requests = client.take_rest_requests();
    let calls = calls(&requests);
    assert!(calls[4].starts_with("PATCH ") && calls[4].ends_with("/messages/copy"));
    assert_eq!(
        requests[4].body.as_ref().unwrap()["singleValueExtendedProperties"][0],
        json!({"id": "SystemTime 0x3FEF", "value": iso(new)})
    );
    assert!(calls[5].starts_with("DELETE ") && calls[5].ends_with("/messages/held"));
    assert!(calls[6].starts_with("POST ") && calls[6].ends_with("/messages/copy/send"));
}

/// Every refusal before the deletion leaves the original scheduled and no
/// copy behind.
#[tokio::test]
async fn reschedule_refuses_before_it_withdraws() {
    let due = from_now(3600);
    let new = from_now(1800);
    let mut relative = message("held", HELD, Some(due));
    relative["singleValueExtendedProperties"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "Integer 0x3fec", "value": "0"}));
    let unwritten = [
        relative,
        message("held", HELD, Some(from_now(30))),
        message("held", HELD, None),
    ];
    for state in unwritten {
        let (client, account) = account(vec![ok(state), trash()]);
        let error = reschedule_send(account, handle("held"), new)
            .await
            .unwrap_err();
        assert_eq!(error.operation(), Some(AccountOperation::RescheduleSend));
        assert_eq!(client.take_rest_requests().len(), 2);
    }
    // Exchange's clock puts the original at its due time, or the new time in
    // the past; or gives no time at all.
    for answer in [
        stamped(due),
        stamped(new),
        ok(json!({"id": "copy"})),
        status(StatusCode::FORBIDDEN),
    ] {
        let (client, account) = account(vec![
            ok(message("held", HELD, Some(due))),
            trash(),
            copied(),
            ok(message("copy", PLAIN, Some(due))),
            answer,
            status(StatusCode::NO_CONTENT),
        ]);
        let error = reschedule_send(account, handle("held"), new)
            .await
            .unwrap_err();
        assert!(error.partial_commit().is_none());
        let calls = calls(&client.take_rest_requests());
        assert_eq!(calls.last().unwrap(), "DELETE /me/messages/copy");
        assert!(!calls.contains(&"DELETE /me/messages/held".to_owned()));
    }
    // A lost copy answer is not repeated.
    let (client, lost) = account(vec![
        ok(message("held", HELD, Some(due))),
        trash(),
        status(StatusCode::NOT_IMPLEMENTED),
    ]);
    let error = reschedule_send(lost, handle("held"), new)
        .await
        .unwrap_err();
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().effect, Some(StepEffect::Copied));
    assert_eq!(record.primary().application, Application::Uncertain);
    assert_eq!(
        record.plan().replay,
        bifrost_types::ReplaySafety::AfterObservation
    );
    assert_eq!(client.take_rest_requests().len(), 3);
    // A copy that could be neither read nor removed was never updated.
    let (_, account) = account(vec![
        ok(message("held", HELD, Some(due))),
        trash(),
        copied(),
        status(StatusCode::FORBIDDEN),
        status(StatusCode::FORBIDDEN),
    ]);
    let error = reschedule_send(account, handle("held"), new)
        .await
        .unwrap_err();
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().effect, None);
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Copied));
    assert_eq!(record.compensations().len(), 1);
}

/// The withdrawn message's copy is what a refused submission leaves, and
/// `draft_send` with the time schedules it.
#[tokio::test]
async fn a_refused_replacement_is_retried_as_a_scheduled_draft() {
    let new = from_now(7200);
    let (_, account) = account(vec![
        ok(message("held", HELD, Some(from_now(3600)))),
        trash(),
        copied(),
        ok(message("copy", PLAIN, None)),
        stamped(SystemTime::now()),
        status(StatusCode::NO_CONTENT),
        status(StatusCode::FORBIDDEN),
        ok(json!({"id": "copy"})),
        status(StatusCode::ACCEPTED),
    ]);
    let error = reschedule_send(account.clone(), handle("held"), new)
        .await
        .unwrap_err();
    let record = error.partial_commit().unwrap();
    assert_eq!(record.primary().effect, Some(StepEffect::Submitted));
    assert_eq!(record.steps()[0].effect(), Some(StepEffect::Cancelled));
    let ErrorScope::Message { id } = &record.primary().targets.refs[0].scope else {
        panic!("the copy is the subject");
    };
    assert_eq!(
        draft_send(account, DraftHandle(id.0.clone()), Some(new))
            .await
            .unwrap(),
        bifrost_types::SubmissionRef::Scheduled(handle("copy"))
    );
}

#[tokio::test]
async fn doors_report_their_own_operation_for_local_refusals() {
    let (client, account) = account(Vec::new());
    let stranger = handle(&crate::account::foreign::qualify_with_owner(
        Some("gone@contoso.com"),
        "held",
    ));
    let cancel = cancel_scheduled_send(account.clone(), stranger.clone())
        .await
        .unwrap_err();
    assert_eq!(
        cancel.operation(),
        Some(AccountOperation::CancelScheduledSend)
    );
    for (handle, at) in [(stranger, 7200), (handle("held"), -60)] {
        let error = reschedule_send(account.clone(), handle, from_now(at))
            .await
            .unwrap_err();
        assert_eq!(error.operation(), Some(AccountOperation::RescheduleSend));
    }
    assert!(client.take_rest_requests().is_empty());
}

#[tokio::test]
async fn the_listing_reports_held_messages_of_every_mailbox() {
    let due = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
    let mut discarded = message("withdrawn", HELD, Some(due));
    discarded["parentFolderId"] = json!("trash-id");
    let (client, account) = account(vec![
        ok(json!({
            "value": [
                message("plain", PLAIN, Some(due)),
                message("held", HELD, Some(due)),
                discarded,
            ],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/messages?page=2",
        })),
        trash(),
        ok(json!({"value": [message("held", HELD, Some(due)), message("now", HELD, None)]})),
        ok(json!({"value": [message("theirs", HELD, Some(due))]})),
        trash(),
    ]);
    let page = scheduled_sends_list(account).await.unwrap();
    let theirs = crate::account::foreign::qualify_with_owner(Some(SHARED), "theirs");
    let listed: Vec<_> = page
        .items
        .iter()
        .map(|send| {
            assert_eq!(send.message.as_ref().unwrap().0, send.handle.0);
            (send.handle.0.as_str(), send.send_at)
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("held", Some(due)),
            ("now", None),
            (theirs.as_str(), Some(due))
        ]
    );
    assert!(page.next_cursor.is_none() && page.skipped_scopes.is_empty());
    let requests = client.take_rest_requests();
    let url = url::Url::parse(&requests[0].url).unwrap();
    assert!(url.path().ends_with("/me/messages"));
    assert!(
        url.query_pairs()
            .any(|(key, value)| key == "$filter" && value == "isDraft eq true")
    );
}

/// An unreadable mailbox is reported beside the others; a draft that cannot
/// be classified makes its mailbox unreadable rather than shorter.
#[tokio::test]
async fn an_unreadable_mailbox_is_a_skipped_scope() {
    let unreadable = json!({"value": [{"id": "d", "isDraft": true}]});
    let (_, listed) = account(vec![
        ok(unreadable.clone()),
        ok(json!({"value": [message("theirs", HELD, None)]})),
        trash(),
    ]);
    let page = scheduled_sends_list(listed).await.unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.skipped_scopes[0].scope, ErrorScope::Account);

    let (_, listed) = account(vec![
        ok(json!({"value": []})),
        status(StatusCode::FORBIDDEN),
    ]);
    let page = scheduled_sends_list(listed).await.unwrap();
    assert_eq!(
        page.skipped_scopes[0].scope,
        ErrorScope::Owner { id: SHARED.into() }
    );

    let (_, listed) = account(vec![ok(unreadable.clone()), ok(unreadable)]);
    let error = scheduled_sends_list(listed).await.unwrap_err();
    assert_eq!(
        error.operation(),
        Some(AccountOperation::ScheduledSendsList)
    );
}
