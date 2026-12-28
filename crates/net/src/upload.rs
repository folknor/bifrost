//! Per-attempt outbound payload admission and header timer accounting.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::task::AtomicWaker;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::time::Instant;

use crate::budget::{BandwidthBudget, BandwidthDirection, Reservation};
use crate::{AccountFuture, Error, TransmissionState};

struct ClockState {
    started: Instant,
    paused: Duration,
    admission: Option<Instant>,
}

/// Time spent waiting for admission is excluded from the header timer.
/// The absolute request deadline remains independent and always runs.
pub(crate) struct HeaderClock {
    state: Mutex<ClockState>,
    waker: AtomicWaker,
}

impl HeaderClock {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ClockState {
                started: Instant::now(),
                paused: Duration::ZERO,
                admission: None,
            }),
            waker: AtomicWaker::new(),
        })
    }

    fn pause(self: &Arc<Self>) -> AdmissionPause {
        self.state
            .lock()
            .expect("header clock lock poisoned")
            .admission = Some(Instant::now());
        self.waker.wake();
        AdmissionPause(Arc::clone(self))
    }

    pub(crate) async fn bound<F: Future>(
        self: &Arc<Self>,
        future: F,
        limit: Option<Duration>,
    ) -> Result<F::Output, Error> {
        let Some(limit) = limit else {
            return Ok(future.await);
        };
        let limit = crate::exchange::bounded_budget(limit);
        let mut future = std::pin::pin!(future);
        let mut timer = Box::pin(tokio::time::sleep(limit));
        futures::future::poll_fn(|cx| {
            self.waker.register(cx.waker());
            // The inner future is polled before the budget is checked, the
            // same order `tokio::time::timeout` uses: a response that is
            // genuinely ready when the task is polled wins, even if the
            // task was polled late. In normal scheduling the timer fires at
            // the limit and wins first. Checking the budget first would only
            // differ for a task starved past its limit, and would then
            // discard a completed response. Reviewed and kept deliberately;
            // re-raise only with a case where a NOT-yet-ready dispatch
            // escapes the limit.
            if let Poll::Ready(result) = future.as_mut().poll(cx) {
                return Poll::Ready(Ok(result));
            }
            let state = self.state.lock().expect("header clock lock poisoned");
            let now = Instant::now();
            let elapsed = state
                .admission
                .unwrap_or(now)
                .duration_since(state.started)
                .saturating_sub(state.paused);
            let paused = state.admission.is_some();
            drop(state);
            if elapsed >= limit {
                return Poll::Ready(Err(Error::Timeout {
                    transmission_state: TransmissionState::InFlight,
                }));
            }
            if paused {
                return Poll::Pending;
            }
            let remaining = limit.saturating_sub(elapsed);
            timer.as_mut().reset(now + remaining);
            match timer.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(Error::Timeout {
                    transmission_state: TransmissionState::InFlight,
                })),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }
}

struct AdmissionPause(Arc<HeaderClock>);

impl Drop for AdmissionPause {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().expect("header clock lock poisoned");
        if let Some(started) = state.admission.take() {
            state.paused += started.elapsed();
        }
        drop(state);
        self.0.waker.wake();
    }
}

pub(crate) struct UploadBody {
    remaining: Bytes,
    budget: BandwidthBudget,
    clock: Arc<HeaderClock>,
    admission: Option<AccountFuture<Reservation>>,
}

impl UploadBody {
    pub(crate) fn new(remaining: Bytes, budget: BandwidthBudget, clock: Arc<HeaderClock>) -> Self {
        Self {
            remaining,
            budget,
            clock,
            admission: None,
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.remaining.len() as u64
    }
}

impl AsyncRead for UploadBody {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.remaining.is_empty() || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let admission = &mut this.admission;
        if admission.is_none() {
            let budget = this.budget.clone();
            let len = this.remaining.len().min(buf.remaining());
            let clock = Arc::clone(&this.clock);
            *admission = Some(Box::pin(async move {
                let _pause = clock.pause();
                budget.ready(BandwidthDirection::Outbound, len).await
            }));
        }
        let mut grant = match admission
            .as_mut()
            .expect("upload admission exists")
            .as_mut()
            .poll(cx)
        {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(grant) => grant,
        };
        *admission = None;
        if !grant.offer() {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let len = grant.granted().min(buf.remaining());
        let bytes = this.remaining.split_to(len);
        // The caller may resume a pending read with a smaller buffer.
        // Charge only what the driver receives, even if it later aborts.
        buf.put_slice(&bytes);
        grant.finish(len);
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test(start_paused = true)]
    async fn exhausted_header_time_cannot_be_paused_by_late_admission() {
        let clock = HeaderClock::new();
        let dispatch_clock = Arc::clone(&clock);
        let dispatch = async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _pause = dispatch_clock.pause();
            futures::future::pending::<()>().await;
        };
        let mut bound = std::pin::pin!(clock.bound(dispatch, Some(Duration::from_secs(1))));
        assert!(futures::FutureExt::now_or_never(bound.as_mut()).is_none());
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(matches!(
            futures::FutureExt::now_or_never(bound.as_mut()),
            Some(Err(Error::Timeout {
                transmission_state: TransmissionState::InFlight
            }))
        ));
    }

    /// The timer is set again at the second poll, after the clock moved.
    #[tokio::test(start_paused = true)]
    async fn a_huge_header_limit_is_a_very_late_one() {
        for limit in [Duration::from_secs(86_400 * 365 * 100), Duration::MAX] {
            let clock = HeaderClock::new();
            let work = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            clock.bound(work, Some(limit)).await.unwrap();
            let clock = HeaderClock::new();
            let started = Instant::now();
            let never = clock.bound(futures::future::pending::<()>(), Some(limit));
            assert!(matches!(never.await, Err(Error::Timeout { .. })));
            assert_eq!(
                started.elapsed().as_secs(),
                crate::exchange::bounded_budget(limit).as_secs()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exact_remaining_hint_and_bounded_frames_survive_admission_pending() {
        let budget = BandwidthBudget::new(Some(2));
        let mut body = UploadBody::new(Bytes::from_static(b"abcde"), budget, HeaderClock::new());
        let mut data = [0; 5];
        assert_eq!(body.len(), 5);
        assert_eq!(body.read(&mut data).await.unwrap(), 2);
        assert_eq!(&data[..2], b"ab");
        assert_eq!(body.len(), 3);
        assert!(futures::FutureExt::now_or_never(body.read(&mut data)).is_none());
        assert_eq!(body.len(), 3);
        assert_eq!(body.read(&mut data).await.unwrap(), 2);
        assert_eq!(&data[..2], b"cd");
        assert_eq!(body.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_an_upload_wait_refunds_before_yield() {
        let budget = BandwidthBudget::new(Some(1));
        budget
            .admit(BandwidthDirection::Outbound, 1)
            .await
            .finish(1);
        let mut body =
            UploadBody::new(Bytes::from_static(b"x"), budget.clone(), HeaderClock::new());
        assert!(futures::FutureExt::now_or_never(body.read(&mut [0])).is_none());
        drop(body);
        assert_eq!(
            budget.reserve(BandwidthDirection::Outbound, 1).ready_at(),
            Instant::now() + Duration::from_secs(1)
        );
    }
}
