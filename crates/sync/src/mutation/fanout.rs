//! Cross-account campaigns and bounded routing for caller-owned channels.

use std::collections::HashMap;
use std::sync::Arc;

use bifrost_types::AccountId;
use futures::stream::{FuturesUnordered, SelectAll, Stream, StreamExt};
use tokio::sync::{mpsc, oneshot};

use super::{MutationCampaign, MutationProgress, MutationReport};
use crate::Error;

/// A campaign report or its preflight error, shared with the progress observer.
pub type AccountMutationResult = Result<Arc<MutationReport>, Arc<Error>>;

/// One result for every addressed account, including unattached accounts.
pub type CrossAccountReport = HashMap<AccountId, AccountMutationResult>;

/// Await for all accounts or use [MutationCampaign::with_progress] to observe
/// individual accounts while the others are still running.
pub type CrossAccountCampaign<'a> = MutationCampaign<'a, CrossAccountReport, CrossAccountProgress>;

/// Account-local events in order, interleaved across accounts.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CrossAccountProgress {
    /// Counts, action numbers, target ids and lag apply to this account alone.
    Update {
        account_id: AccountId,
        progress: MutationProgress,
    },
    /// The same result as in the final map, after this account's last update.
    Finished {
        account_id: AccountId,
        result: AccountMutationResult,
    },
}

pub(crate) fn merge<'a>(
    campaigns: impl Iterator<Item = (AccountId, MutationCampaign<'a>)>,
) -> CrossAccountCampaign<'a> {
    let reports = FuturesUnordered::new();
    let mut streams = SelectAll::new();
    for (account_id, campaign) in campaigns {
        let (report, events) = campaign.with_progress();
        // A paused mailbox must not hide the outcome of a move in another.
        // Keep completion outside the lossy ring, but drain that ring first.
        // Dropping the driver closes both channels without claiming completion.
        let (finish, finished) = oneshot::channel();
        let id = account_id.clone();
        reports.push(async move {
            let result = report.await.map(Arc::new).map_err(Arc::new);
            let _ = finish.send(CrossAccountProgress::Finished {
                account_id: account_id.clone(),
                result: result.clone(),
            });
            (account_id, result)
        });
        let updates = events.map(move |progress| CrossAccountProgress::Update {
            account_id: id.clone(),
            progress,
        });
        streams.push(
            updates
                .chain(futures::stream::once(finished).filter_map(|r| async { r.ok() }))
                .boxed(),
        );
    }
    MutationCampaign {
        report: Box::pin(reports.collect()),
        events: Some(Box::pin(streams)),
    }
}

/// Route a stream to caller-built, bounded per-account channels. A full
/// channel backpressures the input. Return each unknown or closed route's
/// item to the caller so a user's selection cannot disappear silently.
/// Await the handle for input completion.
pub fn partition_by_account<S, T>(
    mut input: S,
    receivers: HashMap<AccountId, mpsc::Sender<T>>,
    mut undelivered: impl FnMut(AccountId, T) + Send + 'static,
) -> tokio::task::JoinHandle<()>
where
    S: Stream<Item = (AccountId, T)> + Unpin + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(async move {
        while let Some((account, item)) = input.next().await {
            let Some(tx) = receivers.get(&account) else {
                undelivered(account, item);
                continue;
            };
            if let Err(error) = tx.send(item).await {
                undelivered(account, error.0);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cross_account_router_drives_both_until_cancelled_with_independent_lag() {
        let accounts = [AccountId("a".into()), AccountId("b".into())];
        let (mut report, events) = merge(accounts.clone().into_iter().zip([33, 35]).map(
            |(id, count)| {
                let campaign = MutationCampaign::new(move |progress| async move {
                    for action in 1..=count {
                        progress.provider(action, false, Default::default());
                    }
                    std::future::pending().await
                });
                (id, campaign)
            },
        ))
        .with_progress();
        assert!(futures::poll!(&mut report).is_pending());
        drop(report);
        let mut lag = HashMap::new();
        let mut updates = 0;
        for event in events.collect::<Vec<_>>().await {
            let CrossAccountProgress::Update {
                account_id,
                progress,
            } = event
            else {
                panic!("cancelled accounts cannot finish");
            };
            match progress {
                MutationProgress::Lagged(count) => {
                    lag.insert(account_id, count);
                }
                _ => updates += 1,
            }
        }
        assert_eq!(updates, 64);
        assert_eq!(lag, HashMap::from_iter(accounts.into_iter().zip([1, 3])));
    }

    #[tokio::test]
    async fn cross_account_router_returns_unknown_and_closed_items() {
        let unknown = AccountId("unknown".into());
        let closed = AccountId("closed".into());
        let live = AccountId("live".into());
        let (lost, mut returned) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::channel(1);
        let (gone, _) = mpsc::channel(1);
        partition_by_account(
            futures::stream::iter([(unknown.clone(), 1), (closed.clone(), 2), (live.clone(), 3)]),
            HashMap::from([(live, tx), (closed.clone(), gone)]),
            move |id, item| lost.send((id, item)).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(returned.recv().await, Some((unknown, 1)));
        assert_eq!(returned.recv().await, Some((closed, 2)));
        assert_eq!(returned.recv().await, None);
        assert_eq!(rx.recv().await, Some(3));
    }
}
