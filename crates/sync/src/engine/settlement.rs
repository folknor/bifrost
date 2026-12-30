//! The worker that settles what accepted sends left on the server.
//!
//! A provider can need a message after it accepted it: JMAP keeps the one of
//! a send that declined its Sent copy in Drafts until the send is final, and
//! a cancel or a reschedule cut short leaves a claim. An Outlook user expects
//! a sent message to leave Drafts by itself, not only when they look at the
//! outbox. The send doors do not wait for it, because that would delay the
//! receipt of an accepted send, so [`Account::settle_sends`] runs here.
//!
//! It runs on a timer. A server need not announce that a message left its
//! queue: Stalwart works that out when it is asked.

use super::context::SlotContext;
use super::*;

/// From attach, a reconnect or a send to the pass after it. A message handed
/// to a relay has commonly left the server by then.
const FIRST: Duration = Duration::from_secs(30);
/// Between passes when nothing happens.
const IDLE: Duration = Duration::from_secs(15 * 60);
/// Backstop for a provider that never answers. The provider keeps what a pass
/// got done, so one cut short here is no loss.
const PASS: Duration = Duration::from_secs(5 * 60);

/// Asks for a pass soon when it is dropped: when the send, cancel or
/// reschedule it was made for ends, however it ends.
pub(super) struct SendsChanged(Arc<Notify>);

impl Drop for SendsChanged {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl AccountSlot {
    /// Held by the caller across the provider call. It names this attachment,
    /// not its account id, which may be attached anew by the time it drops.
    pub(super) fn sends_changed(&self) -> SendsChanged {
        SendsChanged(Arc::clone(&self.sends_changed))
    }
}

/// When the next pass is due.
struct Pace {
    /// `None`: the account has nothing to settle, ever.
    due: Option<tokio::time::Instant>,
    delay: Duration,
}

impl Pace {
    fn new() -> Self {
        let mut pace = Self {
            due: None,
            delay: FIRST,
        };
        pace.soon();
        pace
    }

    /// A pass within [`FIRST`]. Never puts one off: an account that sends
    /// without pause must still get one.
    fn soon(&mut self) {
        self.delay = FIRST;
        let soon = tokio::time::Instant::now() + FIRST;
        self.due = Some(self.due.map_or(soon, |due| due.min(soon)));
    }

    /// The next one, after a pass that came to its own end or ran out of
    /// time. Both wait longer each time, so a walk that never fits in one
    /// pass does not keep the account busy for good.
    fn later(&mut self) {
        self.delay = (self.delay * 2).min(IDLE);
        self.due = Some(tokio::time::Instant::now() + self.delay);
    }

    /// Another try after one that had to give way.
    fn again(&mut self) {
        self.due = Some(tokio::time::Instant::now() + FIRST);
    }

    async fn reached(&self) {
        match self.due {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }
}

enum Pass {
    Ended(Result<(), AccountError>),
    TimedOut,
    /// A pause, a checkpoint or a reconnect came first.
    Interrupted,
}

pub(super) async fn run_send_settlement(ctx: SlotContext) {
    let mut generation = ctx.account_generation_tx.subscribe();
    let mut pace = Pace::new();
    loop {
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            () = ctx.sends_changed.notified() => {
                pace.soon();
                continue;
            }
            Ok(()) = generation.changed() => {
                pace.soon();
                continue;
            }
            () = pace.reached() => {}
        }
        // Before the account is loaded, or a reconnect in between is missed.
        generation.borrow_and_update();
        let gate = super::maintenance::MaintenanceGate {
            control: &ctx.control,
            scheduler: &ctx.scheduler,
            current: &ctx.current,
            throttles: &ctx.throttles,
            account_id: &ctx.account_id,
            shutdown: &ctx.shutdown,
            boundary: ctx.boundary.subscribe(),
            wait_for_run: true,
        };
        let Ok((account, activity, permit)) = gate.acquire(&[]).await else {
            // Only shutdown or its `Stop` refuses a caller that waits.
            ctx.shutdown.cancelled().await;
            return;
        };
        // The turn is what the permit was for. Held through the pass, it could
        // be the one permit a reattach needs before it can replace an account
        // that does not answer, and so interrupt the pass.
        drop(permit);
        let mut boundary = ctx.boundary.subscribe();
        let interrupted = async {
            while boundary.peek() == BoundaryRequest::Run && boundary.changed().await.is_some() {}
        };
        // Every write of a pass is guarded by the state it was decided on, and
        // a crash between two of them is recovered by the next pass. So one
        // that has to give way is dropped.
        let pass = tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            () = interrupted => Pass::Interrupted,
            Ok(()) = generation.changed() => Pass::Interrupted,
            ended = tokio::time::timeout(
                PASS,
                crate::scheduler::WorkKind::Backfill
                    .class()
                    .scope(async { account.settle_sends().await }),
            ) => ended.map_or(Pass::TimedOut, Pass::Ended),
        };
        drop(activity);
        match pass {
            Pass::Interrupted => pace.again(),
            Pass::Ended(Err(error))
                if matches!(
                    error.kind(),
                    bifrost_types::AccountErrorKind::Unsupported(_)
                ) =>
            {
                pace.due = None;
            }
            Pass::Ended(result) => {
                if let Err(error) = result {
                    ctx.throttles.observe(&ctx.account_id, &error);
                    tracing::debug!(
                        target: "bifrost.sync.settlement",
                        account = ?ctx.account_id,
                        error = %error,
                        "settling accepted sends failed; retrying later"
                    );
                }
                pace.later();
            }
            Pass::TimedOut => pace.later(),
        }
    }
}

#[cfg(test)]
#[path = "settlement_tests.rs"]
mod tests;
