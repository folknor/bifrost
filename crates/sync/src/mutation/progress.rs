//! Optional, bounded observation of a caller-driven mutation campaign.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bifrost_types::Progress;
use futures::future::BoxFuture;
use futures::stream::{BoxStream, unfold};
use tokio::sync::broadcast;

use super::{MutationReport, MutationTargetReport};
use crate::Error;

/// Await directly for the report alone, or call [Self::with_progress] before
/// polling to monitor the campaign. The report future drives all provider work.
/// Dropping it cancels the campaign, even if the observer is still alive.
#[must_use = "poll the campaign to run it"]
pub struct MutationCampaign<'a> {
    report: BoxFuture<'a, Result<MutationReport, Error>>,
    receiver: Option<broadcast::Receiver<MutationProgress>>,
}

impl Future for MutationCampaign<'_> {
    type Output = Result<MutationReport, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.receiver.take();
        self.report.as_mut().poll(cx)
    }
}

impl<'a> MutationCampaign<'a> {
    pub(crate) fn new<F>(drive: impl FnOnce(ProgressSink) -> F) -> Self
    where
        F: Future<Output = Result<MutationReport, Error>> + Send + 'a,
    {
        let (sender, receiver) = broadcast::channel(32);
        Self {
            report: Box::pin(drive(ProgressSink { sender, settled: 0 })),
            receiver: Some(receiver),
        }
    }

    /// Poll both halves concurrently, for example with tokio::join!. The
    /// stream ends after the report future completes or is dropped. Dropping
    /// the stream or falling behind never delays a write or its cleanup.
    ///
    /// # Panics
    /// Panics if the campaign has already been polled.
    pub fn with_progress(
        self,
    ) -> (
        BoxFuture<'a, Result<MutationReport, Error>>,
        BoxStream<'static, MutationProgress>,
    ) {
        let receiver = self
            .receiver
            .expect("subscribe before polling the campaign");
        let events = unfold(receiver, |mut rx| async move {
            use broadcast::error::RecvError;
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(RecvError::Lagged(count)) => MutationProgress::Lagged(count),
                Err(RecvError::Closed) => return None,
            };
            Some((event, rx))
        });
        (self.report, Box::pin(events))
    }
}

/// Live updates for one campaign. The final report is authoritative, including
/// for targets with no provider answer or whose last update was provisional.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum MutationProgress {
    /// Provider counters apply only to this stream. Each submission or
    /// read-back gets a new action number, including retries.
    Provider {
        action: u64,
        readback: bool,
        progress: Progress,
    },
    /// Accepted answers or read-back results. Replace earlier rows by id.
    /// The cumulative settled count includes only irrevocable rows emitted
    /// so far. The total counts distinct selected targets.
    Batch {
        settled: usize,
        total: usize,
        rows: Arc<[MutationUpdate]>,
    },
    /// Number of events overwritten before the observer could read them.
    /// Use the next batch's absolute counts and the report for missing rows.
    Lagged(u64),
}

#[derive(Debug, Clone)]
pub struct MutationUpdate {
    pub row: MutationTargetReport,
    /// Retry, observation or cleanup can still change this row.
    pub provisional: bool,
}

pub(crate) struct ProgressSink {
    sender: broadcast::Sender<MutationProgress>,
    settled: usize,
}

impl ProgressSink {
    pub(crate) fn observed(&self) -> bool {
        self.sender.receiver_count() != 0
    }

    pub(crate) fn provider(&self, action: u64, readback: bool, progress: Progress) {
        let _ = self.sender.send(MutationProgress::Provider {
            action,
            readback,
            progress,
        });
    }

    // A slow UI must never park a provider holding activity or admission.
    // Bound both the number of events and the rows retained by each event.
    pub(crate) fn rows(&mut self, total: usize, mut updates: impl Iterator<Item = MutationUpdate>) {
        while self.observed() {
            let rows: Arc<[_]> = updates.by_ref().take(256).collect();
            if rows.is_empty() {
                break;
            }
            self.settled += rows.iter().filter(|update| !update.provisional).count();
            let _ = self.sender.send(MutationProgress::Batch {
                settled: self.settled,
                total,
                rows,
            });
        }
    }
}
