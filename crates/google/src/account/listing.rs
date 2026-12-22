//! The Gmail rebaseline sweep: what exists and how it is labelled, from list
//! requests alone.
//!
//! A message's content never changes, and its flags are labels. So the ids of
//! the mailbox and the ids under each label say everything a sweep has to
//! state. A list request costs 5 quota units for 500 ids where reading those
//! messages costs 10,000, which is minutes of quota instead of hours on a large
//! mailbox. Do not go back to reading messages here: besides the cost, one
//! message Gmail cannot serve would keep every sweep incomplete.
//!
//! The listings are read at different times while the mailbox changes, so the
//! joined rows are a baseline, not a snapshot: a message moved between two
//! listings can show both labels or neither. The offered cursor is the history
//! id sampled before the first listing, and the history after it states every
//! such change again.
//!
//! One assumption stays with Gmail: a listing covers every message that
//! matches it throughout its paging. Gmail documents no such guarantee. The
//! inventory walk rests on it too.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use bifrost_types::{
    AccountError, AccountStream, CoverageDomain, CursorScope, InventoryCompletion, InventoryEvent,
    LabelId, ListedObject, ListingPage, MembershipScope, ObjectId, PartitionEnd, ThreadId,
};
use futures::{StreamExt, TryStreamExt, stream};
use tokio_util::sync::CancellationToken;

use crate::client::GmailClient;
use crate::types::{GmailLabel, GmailMessageStub};

use super::cursor::{GmailChangeState, validate_gmail_profile};
use super::error::{GmailErrorContext, into_account_error};
use super::flags;
use super::inventory::{LIST_PAGE_SIZE, inventory_checkpoint, inventory_walk_refusal};

/// Label listings in flight at once. An account can have thousands of labels,
/// most of them one short page.
const LABEL_LISTINGS: usize = 8;

pub(super) fn rebaseline_stream(
    client: Arc<GmailClient>,
    shutdown: CancellationToken,
    installed: GmailChangeState,
) -> AccountStream<InventoryEvent> {
    Box::pin(async_stream::stream! {
        let started = Instant::now();
        let (client, tally) = client.metered();
        let client = Arc::new(client);
        let swept = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            swept = sweep(&client, &installed) => swept,
        };
        let (objects, checkpoint) = match swept {
            Ok(swept) => swept,
            Err(error) => {
                yield InventoryEvent::Terminated(error);
                return;
            }
        };
        // The first page answers for the whole sweep's time and bytes.
        let mut latency = started.elapsed();
        let mut objects = objects.peekable();
        while objects.peek().is_some() {
            yield InventoryEvent::Listed(ListingPage {
                items: objects.by_ref().take(LIST_PAGE_SIZE as usize).collect(),
                server_latency: std::mem::take(&mut latency),
                bytes_in: tally.take(),
            });
        }
        yield InventoryEvent::Done(InventoryCompletion::complete(
            CoverageDomain::full(CursorScope::Account),
            checkpoint,
            PartitionEnd::Exhausted,
        ));
    })
}

/// Read the whole mailbox's ids and labels. Nothing is yielded before the
/// last request answered, so a sweep that fails stages nothing.
async fn sweep(
    client: &Arc<GmailClient>,
    installed: &GmailChangeState,
) -> Result<
    (
        impl Iterator<Item = ListedObject> + Send + use<>,
        Option<bifrost_types::Checkpoint>,
    ),
    AccountError,
> {
    let classify = |error| into_account_error(error, GmailErrorContext::inventory());
    let profile = client.get_profile().await.map_err(classify)?;
    // A token rotated to another mailbox must not authorize a consumer sweep
    // of the mailbox the user already synced.
    validate_gmail_profile(installed, &profile.email_address).map_err(classify)?;
    let checkpoint = inventory_checkpoint(&profile).map_err(classify)?;
    // Fetched after the history id, never from the cache: a label missing
    // here would be missing from every message, and only labels created after
    // the history id are sure to be reported by it.
    let labels = vocabulary(client)
        .await
        .map_err(|error| into_account_error(error, GmailErrorContext::repair_labels()))?;

    let mut join = Join::default();
    for stub in list(client, &[]).await.map_err(classify)? {
        join.object(stub);
    }
    let requests: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let client = Arc::clone(client);
            let label = label.clone();
            async move { Ok::<_, AccountError>((index, labelled(&client, label).await?)) }
        })
        .collect();
    let mut listings = stream::iter(requests).buffer_unordered(LABEL_LISTINGS);
    while let Some((label, stubs)) = listings.try_next().await? {
        for stub in stubs {
            // An id the first listing lacks is mail all the same.
            let object = join.object(stub);
            join.labelled.push((object, label));
        }
    }

    // Check the owning mailbox again before authorizing completion, in case
    // credentials changed meanwhile.
    let profile = client.get_profile().await.map_err(classify)?;
    validate_gmail_profile(installed, &profile.email_address).map_err(classify)?;

    let names = flags::label_name_index(&labels);
    let ids: Vec<String> = labels.into_iter().map(|label| label.id).collect();
    Ok((join.rows(ids, names), checkpoint))
}

/// The mailbox's labels, as Gmail lists them now.
///
/// Gmail lists its system labels for every mailbox. An answer without them is
/// no vocabulary: believing it would mark all mail read or strip its labels,
/// and no later history entry would put that right. The answer is not shared
/// with the account's label cache either, which a flag change relies on.
async fn vocabulary(client: &GmailClient) -> crate::Result<Vec<GmailLabel>> {
    let labels = client.list_labels().await?;
    let lists = |id: &&str| labels.iter().any(|label| label.id == **id);
    if [
        flags::LABEL_INBOX,
        flags::LABEL_STARRED,
        flags::LABEL_UNREAD,
    ]
    .iter()
    .all(lists)
    {
        Ok(labels)
    } else {
        Err(crate::Error::provider_response(
            crate::error::ProviderFault::ContractViolation,
            "Gmail labels.list left out its system labels",
        ))
    }
}

/// Every id under one label.
async fn labelled(
    client: &GmailClient,
    label: GmailLabel,
) -> Result<Vec<GmailMessageStub>, AccountError> {
    let classify = |error| into_account_error(error, GmailErrorContext::inventory());
    let deletable = flags::label_is_user(&label);
    let label = [label.id];
    let error = match list(client, &label).await {
        Ok(stubs) => return Ok(stubs),
        Err(error) => classify(error),
    };
    if !deletable || !error.recovery().is_item_local() {
        return Err(error);
    }
    // The user may have deleted the label since it was listed. Then no
    // message carries it.
    let current = vocabulary(client).await.map_err(classify)?;
    if current.iter().any(|held| held.id == label[0]) {
        return Err(error);
    }
    Ok(Vec::new())
}

/// Every id one listing holds, Spam and Trash included.
async fn list(client: &GmailClient, label: &[String]) -> crate::Result<Vec<GmailMessageStub>> {
    let mut stubs = Vec::new();
    let mut token = None;
    let mut seen = HashSet::new();
    let mut pages = 0;
    loop {
        let page = client
            .list_messages(None, label, Some(LIST_PAGE_SIZE), token.as_deref())
            .await?;
        pages += 1;
        if let Some(refusal) =
            inventory_walk_refusal(&mut seen, pages, page.next_page_token.as_deref())
        {
            return Err(refusal.into());
        }
        stubs.extend(page.messages);
        token = page.next_page_token;
        if token.is_none() {
            return Ok(stubs);
        }
    }
}

/// The listings joined by message id. Flat, because it holds one row per
/// message and one per label on it, for the whole mailbox.
#[derive(Default)]
struct Join {
    index: HashMap<String, usize>,
    /// By object, where Gmail named a thread. `None` is the common case of a
    /// thread named like the message, kept without a second copy of the id.
    threads: HashMap<usize, Option<String>>,
    /// Object and label, by index.
    labelled: Vec<(usize, usize)>,
}

impl Join {
    fn object(&mut self, stub: GmailMessageStub) -> usize {
        let next = self.index.len();
        let thread = stub
            .thread_id
            .map(|thread| (thread != stub.id).then_some(thread));
        let object = *self.index.entry(stub.id).or_insert(next);
        if let Some(thread) = thread {
            self.threads.insert(object, thread);
        }
        object
    }

    fn rows(
        self,
        labels: Vec<String>,
        names: flags::LabelNameIndex,
    ) -> impl Iterator<Item = ListedObject> + Send + use<> {
        let Self {
            index,
            mut threads,
            mut labelled,
        } = self;
        let mut objects: Vec<(usize, String)> =
            index.into_iter().map(|(id, object)| (object, id)).collect();
        objects.sort_unstable_by_key(|(object, _)| *object);
        labelled.sort_unstable();
        labelled.dedup();
        let mut labelled = labelled.into_iter().peekable();
        objects.into_iter().map(move |(object, id)| {
            let mut held = Vec::new();
            while let Some((_, label)) = labelled.next_if(|(owner, _)| *owner == object) {
                held.push(labels[label].clone());
            }
            ListedObject {
                thread_id: threads
                    .remove(&object)
                    .map(|thread| ThreadId(thread.unwrap_or_else(|| id.clone()))),
                id: ObjectId(id),
                flags: flags::flag_set_indexed(&held, &names),
                memberships: held
                    .into_iter()
                    .map(|label| MembershipScope::Label(LabelId(label)))
                    .collect(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use bifrost_net::test_support::{Canned, ScriptedDispatch, canned};
    use bifrost_net::{NetConfig, RetryPolicy, StaticTokenSource};
    use http::StatusCode;
    use serde_json::json;

    use super::*;

    fn ok_json(value: &serde_json::Value) -> Canned {
        Canned::Response {
            status: StatusCode::OK,
            headers: http::header::HeaderMap::new(),
            body: value.to_string().into(),
        }
    }

    /// Sweep a mailbox that answers each listing by its label (`""` for the
    /// whole mailbox), one page per inner list. `None` refuses the label.
    /// `labels` is what each successive label request answers.
    async fn swept(
        labels: Vec<Vec<&'static str>>,
        listing: fn(&str) -> Option<Vec<Vec<&'static str>>>,
    ) -> (Vec<InventoryEvent>, Vec<String>) {
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let history = std::sync::atomic::AtomicUsize::new(9);
        let script = ScriptedDispatch::responding(move |request| {
            let path = request.url.path();
            let answer = if path.ends_with("/profile") {
                let id = history.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ok_json(&json!({
                    "emailAddress": "person@example.com",
                    "historyId": id.to_string(),
                }))
            } else if path.ends_with("/labels") {
                let call = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let held: Vec<_> = labels[call.min(labels.len() - 1)]
                    .iter()
                    .map(|id| {
                        let owner = if id.starts_with("Label_") {
                            "user"
                        } else {
                            "system"
                        };
                        json!({ "id": id, "name": format!("name of {id}"), "type": owner })
                    })
                    .collect();
                ok_json(&json!({ "labels": held }))
            } else {
                assert!(
                    path.ends_with("/messages"),
                    "a sweep reads no message: {path}"
                );
                let query = |wanted: &str| {
                    request
                        .url
                        .query_pairs()
                        .find(|(name, _)| name == wanted)
                        .map(|(_, value)| value.into_owned())
                };
                assert_eq!(query("includeSpamTrash").as_deref(), Some("true"));
                match listing(&query("labelIds").unwrap_or_default()) {
                    Some(pages) => {
                        let page: usize =
                            query("pageToken").map_or(0, |token| token.parse().expect("token"));
                        let messages: Vec<_> = pages
                            .get(page)
                            .into_iter()
                            .flatten()
                            .map(|id| match *id {
                                "b" => json!({ "id": id }),
                                "c" => json!({ "id": id, "threadId": id }),
                                _ => json!({ "id": id, "threadId": "t" }),
                            })
                            .collect();
                        let mut body = json!({ "messages": messages });
                        if page + 1 < pages.len() {
                            body["nextPageToken"] = json!((page + 1).to_string());
                        }
                        ok_json(&body)
                    }
                    None => canned(
                        StatusCode::BAD_REQUEST,
                        br#"{"error":{"code":400,"message":"Invalid label","errors":[{"domain":"global","reason":"invalidArgument"}]}}"#,
                    ),
                }
            };
            Box::pin(async move { answer })
        });
        let net = bifrost_net::test_support::scripted_account(
            &script,
            NetConfig::default(),
            Vec::new(),
            Arc::new(StaticTokenSource::new("token", None)),
            RetryPolicy::disabled(),
        );
        let events = rebaseline_stream(
            Arc::new(GmailClient::with_account_net("https://gmail.test", net)),
            CancellationToken::new(),
            GmailChangeState {
                history_id: 1,
                profile_email: "person@example.com".into(),
                schema_version: 1,
            },
        )
        .collect()
        .await;
        let paths = script
            .requests()
            .iter()
            .map(|request| request.url.path().to_owned())
            .collect();
        (events, paths)
    }

    fn rows(events: &[InventoryEvent]) -> Vec<(String, Vec<String>, bool)> {
        let mut rows: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                InventoryEvent::Listed(page) => Some(&page.items),
                _ => None,
            })
            .flatten()
            .map(|object| {
                let labels = object
                    .memberships
                    .iter()
                    .map(|membership| match membership {
                        MembershipScope::Label(label) => label.0.clone(),
                        other => panic!("unexpected membership {other:?}"),
                    })
                    .collect();
                let seen = object.flags == flags::flag_set_indexed(&[], &Default::default());
                (object.id.0.clone(), labels, seen)
            })
            .collect();
        rows.sort();
        rows
    }

    /// Labels come from their own listings, over all pages. Mail only a
    /// label's listing holds is listed too, and mail under no label is read.
    #[tokio::test]
    async fn a_sweep_joins_every_label_listing_without_reading_a_message() {
        let (events, paths) = swept(vec![vec!["INBOX", "STARRED", "UNREAD"]], |label| {
            Some(match label {
                "" => vec![vec!["a"], vec!["b", "c"]],
                "INBOX" => vec![vec!["a"], vec!["late"]],
                "UNREAD" => vec![vec!["a", "b"]],
                _ => vec![vec![]],
            })
        })
        .await;
        let row = |id: &str, labels: &[&str], seen| {
            (
                id.to_owned(),
                labels.iter().map(ToString::to_string).collect::<Vec<_>>(),
                seen,
            )
        };
        assert_eq!(
            rows(&events),
            [
                row("a", &["INBOX", "UNREAD"], false),
                row("b", &["UNREAD"], false),
                row("c", &[], true),
                row("late", &["INBOX"], true),
            ]
        );
        let mut threads: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                InventoryEvent::Listed(page) => Some(&page.items),
                _ => None,
            })
            .flatten()
            .map(|object| {
                let thread = object.thread_id.as_ref().map(|thread| thread.0.as_str());
                (object.id.0.as_str(), thread)
            })
            .collect();
        threads.sort_unstable();
        assert_eq!(
            threads,
            [
                ("a", Some("t")),
                ("b", None),
                ("c", Some("c")),
                ("late", Some("t"))
            ],
            "a thread Gmail did not name stays unknown"
        );
        let Some(InventoryEvent::Done(done)) = events.last() else {
            panic!("a completed sweep: {events:?}");
        };
        assert!(done.coverage.is_complete());
        assert_eq!(
            done.checkpoint.accepted(false),
            Some(&bifrost_types::Checkpoint::Change(
                super::super::cursor::cursor_for_history(9, "person@example.com")
            )),
            "the history id from before the listings, not the later one"
        );
        assert_eq!(
            paths.len(),
            9,
            "two profiles, one label list, six pages: {paths:?}"
        );
    }

    /// A label deleted since the vocabulary was read is on no message. One
    /// that still exists and cannot be listed ends the sweep: its absence
    /// would strip it from every message.
    #[tokio::test]
    async fn an_unlistable_label_ends_the_sweep_unless_it_is_gone() {
        let listing = |label: &str| match label {
            "" => Some(vec![vec!["a"]]),
            "Label_1" => None,
            "UNREAD" => Some(vec![vec!["a"]]),
            _ => Some(vec![vec![]]),
        };
        let (events, _) = swept(
            vec![
                vec!["INBOX", "STARRED", "UNREAD", "Label_1"],
                vec!["INBOX", "STARRED", "UNREAD"],
            ],
            listing,
        )
        .await;
        assert_eq!(rows(&events), [("a".into(), vec!["UNREAD".into()], false)]);
        assert!(matches!(events.last(), Some(InventoryEvent::Done(_))));

        let (events, _) = swept(vec![vec!["INBOX", "STARRED", "UNREAD", "Label_1"]], listing).await;
        assert!(matches!(events.as_slice(), [InventoryEvent::Terminated(_)]));
    }

    /// A label list without the system labels would mark every message read or
    /// unstarred, whether it is the sweep's vocabulary or the check for a
    /// deleted label. Nobody can delete a system label, so one that cannot be
    /// listed ends the sweep whatever that check says.
    #[tokio::test]
    async fn a_label_list_without_the_system_labels_ends_the_sweep() {
        for labels in [vec![], vec!["Label_1"], vec!["INBOX", "UNREAD"]] {
            let (events, _) = swept(vec![labels], |_| Some(vec![vec!["a"]])).await;
            assert!(matches!(events.as_slice(), [InventoryEvent::Terminated(_)]));
        }
        let system = vec!["INBOX", "STARRED", "UNREAD"];
        let (events, _) = swept(
            vec![[&system[..], &["Label_1"]].concat(), vec![]],
            |label| (label != "Label_1").then(|| vec![vec!["a"]]),
        )
        .await;
        assert!(matches!(events.as_slice(), [InventoryEvent::Terminated(_)]));
        // The second is a system label this build does not know.
        for unlistable in ["IMPORTANT", "NEW_IN_GMAIL"] {
            let (events, _) = swept(
                vec![[&system[..], &[unlistable]].concat(), system.clone()],
                |label| (!["IMPORTANT", "NEW_IN_GMAIL"].contains(&label)).then(|| vec![vec!["a"]]),
            )
            .await;
            assert!(matches!(events.as_slice(), [InventoryEvent::Terminated(_)]));
        }
    }
}
