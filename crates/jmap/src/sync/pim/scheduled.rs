//! `scheduled_sends_list`: the pending `EmailSubmission`s of every owner.
//!
//! A readable owner is also swept for held Emails whose send went out
//! (`held_send`) and for claims a cancel or reschedule left unsettled
//! (`schedule_claim`); the sweep's own failures never touch the listing, and
//! one that `Account::settle_sends` is running already is not waited for.
//!
//! Each owner's queue is read as one pinned walk: `EmailSubmission/query`
//! filtered to `undoStatus: pending`, paged until the server's own `total`
//! (or an empty page) ends it under an unmoved `queryState`, then the rows
//! read back with `EmailSubmission/get` in `maxObjectsInGet` chunks. The
//! status is read again on the rows, because the query and the get are two
//! instants: a submission that went out or was cancelled in between is no
//! longer pending and is not listed.
//!
//! A server may filter by the status it stored at acceptance and compute the
//! one a row answers (`held_send::standing`), so that walk can miss sends
//! that wait in the queue. A second walk asks for those by time: due from
//! [`RETRIED_FOR`] ago on. Only a readable `pending` lists one, since nothing
//! else says that it is queued. On such a server a send its relay still
//! retries after that is not shown. Reading everything ever sent at every
//! listing is the alternative, and nothing is written on the strength of the
//! listing.
//!
//! One owner that cannot be read is a skipped scope, not a failed call: an
//! Outlook user whose delegate's outbox is unreachable still expects to see,
//! and stop, the sends queued in their own mailbox. Only a call where no
//! owner could be read at all is an error.

use std::sync::Arc;
use tokio::sync::Mutex;

use super::schedule_claim::{Extent, Kind, asks_to_wait, sweep};
use super::{SubmissionAccount, to_acct_err};
use crate::email_submission::{
    EmailSubmission, EmailSubmissionGet, EmailSubmissionId, EmailSubmissionQuery, UndoStatus,
    query::Filter,
};
use bifrost_types::{
    AccountError, AccountErrorKind, AccountFuture, AccountOperation, ErrorScope, ObjectId, Page,
    ScheduledSend, ScheduledSendHandle, SkippedScope,
};

const OP: AccountOperation = AccountOperation::ScheduledSendsList;

/// Ids asked for per `EmailSubmission/query` page. The server may clamp it;
/// the walk never reads a short page as the end.
const PAGE: usize = 256;

/// How long a relay commonly retries a message (RFC 5321 section 4.5.4.1).
const RETRIED_FOR: jiff::SignedDuration = jiff::SignedDuration::from_hours(5 * 24);

pub(crate) fn scheduled_sends_list(
    owners: Vec<SubmissionAccount>,
    walks: Arc<Mutex<super::schedule_claim::Walks>>,
) -> AccountFuture<Result<Page<ScheduledSend>, AccountError>> {
    Box::pin(async move {
        if owners.is_empty() {
            return Err(crate::sync::error::unsupported_error(
                OP,
                None,
                bifrost_types::UnsupportedReason::SubmissionUnavailable,
                "no account in this JMAP session serves submission",
            ));
        }
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        let mut first_error = None;
        let mut any_read = false;
        // Until the server asks to wait.
        let mut sweeping = true;
        for owner in owners {
            let skip = |error| SkippedScope {
                scope: ErrorScope::Owner {
                    id: bifrost_types::PrincipalId(owner.id_str().to_owned()),
                },
                error,
            };
            match owner_pending(&owner).await {
                Ok((mut pending, incomplete)) => {
                    any_read = true;
                    items.append(&mut pending);
                    sweeping &= !incomplete.as_ref().is_some_and(asks_to_wait);
                    skipped.extend(incomplete.map(skip));
                    if !sweeping {
                        continue;
                    }
                    // The owner's queue was just read, so this is when sends that
                    // declined their Sent copy are seen to have gone out: their
                    // held Emails are removed here, best effort (`held_send`).
                    // The positions live on the account, including for live
                    // owners whose routing slot is rebuilt on each call.
                    let Ok(mut walks) = walks.try_lock() else {
                        continue;
                    };
                    // Filed Emails under a cancel or reschedule claim have
                    // their own recovery window.
                    for kind in [Kind::Held, Kind::Filed] {
                        let position = walks.position(&owner, kind);
                        let swept = sweep(&owner, kind, position, Extent::Window).await;
                        if swept.is_err_and(|error| asks_to_wait(&error)) {
                            sweeping = false;
                            break;
                        }
                    }
                }
                Err(error) => {
                    sweeping &= !asks_to_wait(&error);
                    first_error.get_or_insert_with(|| error.clone());
                    skipped.push(skip(error));
                }
            }
        }
        if !any_read {
            return Err(first_error.expect("every owner failed"));
        }
        Ok(Page::single(items, Vec::new(), skipped))
    })
}

/// Every pending submission of one owner, with its owner-qualified handle.
/// An error beside them: more may be queued, and the consumer keeps what it
/// knew of this owner. The sends the server itself calls pending are never
/// lost to a failure to look for others.
async fn owner_pending(
    owner: &SubmissionAccount,
) -> Result<(Vec<ScheduledSend>, Option<AccountError>), AccountError> {
    let ids = submission_ids(owner, Filter::undo_status(UndoStatus::Pending)).await?;
    let mut listed = pending_rows(owner, &ids, pending_row).await?;
    let more = async {
        let known: std::collections::HashSet<_> = ids.iter().collect();
        let due = jiff::Timestamp::now()
            .checked_sub(RETRIED_FOR)
            .unwrap_or(jiff::Timestamp::MIN);
        let mut recent = submission_ids(owner, Filter::after(due)).await?;
        recent.retain(|id| !known.contains(id));
        pending_rows(owner, &recent, |owner, id, row| {
            matches!(row.undo_status(), Some(UndoStatus::Pending))
                .then(|| pending_row(owner, id, row))
                .flatten()
        })
        .await
    };
    let incomplete = match more.await {
        Ok(more) => {
            listed.extend(more);
            None
        }
        // The server's own pending list is then all there is to ask for.
        Err(error) if matches!(error.kind(), AccountErrorKind::Unsupported(_)) => None,
        Err(error) => Some(error),
    };
    Ok((listed, incomplete))
}

async fn pending_rows(
    owner: &SubmissionAccount,
    ids: &[EmailSubmissionId],
    row_of: impl Fn(&SubmissionAccount, &EmailSubmissionId, &EmailSubmission) -> Option<ScheduledSend>,
) -> Result<Vec<ScheduledSend>, AccountError> {
    let chunk = owner.limits.max_objects_in_get.get();
    let mut listed = Vec::new();
    for ids in ids.chunks(chunk) {
        let response = owner
            .call(EmailSubmissionGet::new().ids(ids.to_vec()))
            .await
            .map_err(to_acct_err(OP))?;
        for id in ids {
            let row = match response.answer(id, |row| row.id() == Some(id)) {
                // Gone between the query and the read: no longer queued.
                crate::core::answer::IdAnswer::NotFound(_) => continue,
                answer => answer
                    .into_result(id.as_str(), response.answer_context)
                    .map_err(to_acct_err(OP))?,
            };
            if let Some(send) = row_of(owner, id, row) {
                listed.push(send);
            }
        }
    }
    Ok(listed)
}

/// A row read back as still pending, as the consumer sees it. A row whose
/// status moved on is dropped; one with no readable status is kept, since
/// the query just matched it as pending and hiding a send the user may
/// still stop is the worse error.
fn pending_row(
    owner: &SubmissionAccount,
    id: &EmailSubmissionId,
    row: &EmailSubmission,
) -> Option<ScheduledSend> {
    if matches!(
        row.undo_status(),
        Some(UndoStatus::Final | UndoStatus::Canceled)
    ) {
        return None;
    }
    Some(ScheduledSend::new(
        ScheduledSendHandle(owner.public_id(id.as_str())),
        row.email_id()
            .filter(|email| !email.as_str().is_empty())
            .map(|email| ObjectId(owner.public_id(email.as_str()))),
        row.send_at().and_then(super::unix_to_system_time),
    ))
}

/// The ids of every submission of one owner that matches `filter`, walked
/// under one pinned `queryState`.
async fn submission_ids(
    owner: &SubmissionAccount,
    filter: Filter,
) -> Result<Vec<EmailSubmissionId>, AccountError> {
    let mut ids: Vec<EmailSubmissionId> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pinned: Option<String> = None;
    loop {
        let position = u64::try_from(ids.len()).unwrap_or(u64::MAX);
        let query = EmailSubmissionQuery::new()
            .filter(filter.clone())
            .position(
                crate::core::query::QueryPosition::try_from(position)
                    .map_err(|_| contract("the pending submission listing overflowed"))?,
            )
            .limit(PAGE)
            .calculate_total(true);
        let response = owner.call(query).await.map_err(to_acct_err(OP))?;
        let state = response.query_state().to_string();
        match pinned.as_deref() {
            None => pinned = Some(state),
            // The queue changed under the walk; a later page would index a
            // different list. Repeat the listing.
            Some(pinned) if pinned != state => {
                return Err(crate::sync::error::search_result_set_superseded(OP));
            }
            Some(_) => {}
        }
        let served_from = response.position();
        let total = response.total();
        let page = response.into_ids();
        // Every page, the first included, must begin where it was asked to:
        // a window served from elsewhere would skip queued sends silently.
        if !page.is_empty() && served_from != position {
            return Err(contract(
                "EmailSubmission/query served a page from another position under an unmoved queryState",
            ));
        }
        if page.is_empty() {
            // An empty page ends the walk only if the server's own total
            // agrees; one that still promises rows would hide them.
            if total.is_some_and(|total| ids.len() < total) {
                return Err(contract(
                    "EmailSubmission/query returned no rows before the total it reported",
                ));
            }
            break;
        }
        for id in page {
            if !seen.insert(id.clone()) {
                return Err(contract(
                    "EmailSubmission/query named one submission twice under an unmoved queryState",
                ));
            }
            ids.push(id);
        }
        if total.is_some_and(|total| ids.len() >= total) {
            break;
        }
    }
    Ok(ids)
}

fn contract(message: &'static str) -> AccountError {
    crate::sync::error::contract_violation(OP, None, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `primary` queues three pending submissions, served two per page;
    /// `sub-2` has gone out by the time it is read back. `shared` refuses
    /// every call.
    #[derive(Clone, Default)]
    struct Queue {
        calls: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        /// What the walk by time answers: these ids, or a method error.
        recent: Vec<&'static str>,
        recent_error: Option<&'static str>,
    }

    impl Queue {
        fn recent(&self, call: &serde_json::Value, account: &str) -> serde_json::Value {
            if let Some(error) = self.recent_error {
                return json!(["error", {"type": error}, call[2]]);
            }
            json!([call[0], {"accountId": account, "queryState": "q1",
                "canCalculateChanges": false, "position": 0,
                "total": self.recent.len(), "ids": self.recent}, call[2]])
        }
    }

    #[allow(clippy::unwrap_in_result)]
    impl crate::test_wire::ServerDouble for Queue {
        fn api_request(
            &self,
            _url: &str,
            body: Vec<u8>,
        ) -> Result<bytes::Bytes, crate::test_wire::Refused> {
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let call = &request["methodCalls"][0];
            self.calls.lock().unwrap().push(call.clone());
            let (method, args) = (call[0].as_str().unwrap(), &call[1]);
            let account = args["accountId"].as_str().unwrap();
            let answer = if account == "shared" {
                json!(["error", {"type": "forbidden"}, call[2]])
            } else if method == "EmailSubmission/query" {
                if args["filter"]["after"].is_string() {
                    let answer = self.recent(call, account);
                    return Ok(bytes::Bytes::from(
                        json!({"sessionState": "session-1", "methodResponses": [answer]})
                            .to_string(),
                    ));
                }
                assert_eq!(args["filter"], json!({"undoStatus": "pending"}));
                let all = ["sub-1", "sub-2", "sub-3"];
                let from = usize::try_from(args["position"].as_u64().unwrap()).unwrap();
                let ids: Vec<_> = all.iter().skip(from).take(2).collect();
                // `skewed` echoes a window it was not asked for; `short`
                // promises rows it never serves.
                let echoed = if account == "skewed" { from + 1 } else { from };
                let total = if account == "short" { 5 } else { 3 };
                json!([method, {"accountId": account, "queryState": "q1",
                    "canCalculateChanges": false, "position": echoed, "total": total,
                    "ids": ids}, call[2]])
            } else {
                let rows: Vec<_> = args["ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| {
                        json!({"id": id, "emailId": format!("e-{}", id.as_str().unwrap()),
                        "sendAt": "2100-01-01T00:00:00Z",
                        "undoStatus": match id.as_str().unwrap() {
                            "sub-2" | "sent" => json!("final"),
                            "odd" => json!(null),
                            _ => json!("pending"),
                        }})
                    })
                    .collect();
                json!([method, {"accountId": account, "state": "s1", "list": rows,
                    "notFound": []}, call[2]])
            };
            Ok(bytes::Bytes::from(
                json!({"sessionState": "session-1", "methodResponses": [answer]}).to_string(),
            ))
        }
    }

    fn session() -> crate::core::session::Session {
        let account = json!({"name": "A", "isPersonal": true, "isReadOnly": false,
            "accountCapabilities": {"urn:ietf:params:jmap:submission": {"maxDelayedSend": 3600}}});
        serde_json::from_value(json!({
            "capabilities": {
                "urn:ietf:params:jmap:core": {
                    "maxSizeUpload": 100_000, "maxConcurrentUpload": 2, "maxSizeRequest": 100_000,
                    "maxConcurrentRequests": 4, "maxCallsInRequest": 8, "maxObjectsInGet": 256,
                    "maxObjectsInSet": 256, "collationAlgorithms": []
                },
                "urn:ietf:params:jmap:submission": {}
            },
            "accounts": {"primary": account.clone(), "shared": account},
            "primaryAccounts": {"urn:ietf:params:jmap:submission": "primary"},
            "username": "user@example.test",
            "apiUrl": "https://example.test/jmap/api",
            "downloadUrl": "https://example.test/download/{accountId}/{blobId}/{name}/{type}",
            "uploadUrl": "https://example.test/upload/{accountId}",
            "eventSourceUrl": "https://example.test/eventsource",
            "state": "session-1"
        }))
        .unwrap()
    }

    fn owner(server: &Queue, id: &str) -> SubmissionAccount {
        let client = crate::client::Client::with_transport(
            server.clone(),
            session(),
            "https://example.test/.well-known/jmap",
        )
        .unwrap();
        SubmissionAccount::new(client, id)
    }

    /// The whole queue is walked past a clamped page, rows that left the
    /// queue are dropped, every handle and message id names its owner, and
    /// an unreadable owner is a skipped scope beside the readable one.
    #[tokio::test]
    async fn the_listing_walks_every_owner_and_skips_an_unreadable_one() {
        let server = Queue::default();
        let page = scheduled_sends_list(
            vec![owner(&server, "primary"), owner(&server, "shared")],
            Arc::default(),
        )
        .await
        .expect("one owner was readable");
        let handles: Vec<_> = page
            .items
            .iter()
            .map(|send| send.handle.0.clone())
            .collect();
        assert_eq!(
            handles,
            [
                crate::sync::foreign::encode_object("primary", "sub-1"),
                crate::sync::foreign::encode_object("primary", "sub-3"),
            ]
        );
        assert_eq!(
            page.items[0].message,
            Some(ObjectId(crate::sync::foreign::encode_object(
                "primary", "e-sub-1"
            )))
        );
        assert!(page.items[0].send_at.is_some());
        assert!(page.next_cursor.is_none());
        assert_eq!(page.skipped_scopes.len(), 1);
        assert_eq!(
            page.skipped_scopes[0].scope,
            ErrorScope::Owner {
                id: bifrost_types::PrincipalId("shared".into())
            }
        );

        let error = scheduled_sends_list(vec![owner(&server, "shared")], Arc::default())
            .await
            .expect_err("nothing could be read");
        assert_eq!(error.operation(), Some(OP));
    }

    /// A server that filters by the status it stored at acceptance does not
    /// call a schedule pending. The walk by time finds it, and its row says
    /// so. A sent one, one without a status and one listed already add
    /// nothing. Where that walk fails, the sends the server does call pending
    /// are listed all the same.
    #[tokio::test]
    async fn a_schedule_the_pending_filter_misses_is_listed() {
        let all = ["sub-1", "sub-3", "missed"];
        for (recent, error, expected, whole) in [
            (vec!["sub-1", "sent", "odd", "missed"], None, &all[..], true),
            (vec![], Some("unsupportedFilter"), &all[..2], true),
            (vec![], Some("serverFail"), &all[..2], false),
        ] {
            let server = Queue {
                recent,
                recent_error: error,
                ..Queue::default()
            };
            let page = scheduled_sends_list(vec![owner(&server, "primary")], Arc::default())
                .await
                .expect("the queue was read");
            let handles: Vec<_> = page
                .items
                .iter()
                .map(|send| send.handle.0.clone())
                .collect();
            let expected: Vec<_> = expected
                .iter()
                .map(|id| crate::sync::foreign::encode_object("primary", id))
                .collect();
            assert_eq!(handles, expected, "{error:?}");
            assert_eq!(page.skipped_scopes.is_empty(), whole, "{error:?}");
        }
    }

    /// A walk the server cannot have served faithfully fails the owner
    /// rather than ending with sends missing: a first page from another
    /// position, or an empty page short of the reported total.
    #[tokio::test]
    async fn a_listing_walk_the_server_broke_fails_rather_than_hides_sends() {
        let server = Queue::default();
        for broken in ["skewed", "short"] {
            let error = scheduled_sends_list(vec![owner(&server, broken)], Arc::default())
                .await
                .expect_err("the walk cannot be trusted");
            assert_eq!(
                error.kind(),
                &bifrost_types::AccountErrorKind::Protocol(
                    bifrost_types::ProtocolErrorKind::ContractViolation
                ),
                "{broken}: {error:?}"
            );
        }
    }
}
