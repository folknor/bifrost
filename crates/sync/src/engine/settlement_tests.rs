use super::*;
use crate::Control;
use crate::test_common::{StubAccount, StubFactory};
use std::sync::Mutex;
use tokio::time::Instant;

/// How a scripted pass goes.
#[derive(Clone, Copy)]
enum Script {
    Ends,
    Hangs,
    Unsupported,
}

struct Rig {
    engine: SyncEngine,
    control: SyncControl,
    id: AccountId,
    /// When each pass started, counted from attach.
    passes: Arc<Mutex<Vec<Duration>>>,
}

impl Rig {
    async fn attach(script: Script) -> Self {
        Self::attach_within(script, crate::scheduler::ConcurrencyBudget::default()).await
    }

    async fn attach_within(script: Script, budget: crate::scheduler::ConcurrencyBudget) -> Self {
        let passes = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let account = |passes: &Arc<Mutex<Vec<Duration>>>| {
            let mut account = StubAccount::new(Vec::new());
            let passes = Arc::clone(passes);
            account.lanes.pages.settle_sends = Some(Arc::new(move || {
                passes.lock().unwrap().push(start.elapsed());
                Box::pin(async move {
                    match script {
                        Script::Ends => Ok(()),
                        Script::Hangs => std::future::pending().await,
                        Script::Unsupported => Err(AccountError::unsupported(
                            bifrost_types::AccountOperation::ScheduledSendsList,
                            bifrost_types::Protocol::Jmap,
                        )),
                    }
                })
            }));
            Arc::new(account)
        };
        let engine = SyncEngine::builder(Arc::new(crate::InMemoryCheckpointStore::new()))
            .budget(budget)
            .build()
            .expect("engine");
        let id = AccountId("settlement".into());
        let factory = StubFactory::queue(vec![account(&passes), account(&passes)]);
        let control = engine
            .attach(id.clone(), Arc::new(factory))
            .await
            .expect("attach");
        Self {
            engine,
            control,
            id,
            passes,
        }
    }

    fn passes(&self) -> Vec<u64> {
        let passes = self.passes.lock().unwrap();
        passes.iter().map(Duration::as_secs).collect()
    }

    async fn send(&self) {
        let _ = self
            .engine
            .cancel_scheduled_send(&self.id, bifrost_types::ScheduledSendHandle("s".into()))
            .await;
    }
}

async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// Passes run without anyone asking, ever less often, and a send brings the
/// next one forward.
#[tokio::test(start_paused = true)]
async fn sends_are_settled_unasked_and_soon_after_each_one() {
    let rig = Rig::attach(Script::Ends).await;
    wait(500).await;
    assert_eq!(rig.passes(), [30, 90, 210, 450]);
    rig.send().await;
    wait(100).await;
    assert_eq!(rig.passes()[4..], [530, 590]);
    wait(4 * 3600).await;
    let passes = rig.passes();
    let [.., before, last] = passes[..] else {
        unreachable!()
    };
    assert_eq!(last - before, IDLE.as_secs());
    rig.engine.detach(&rig.id).await.expect("detach");
}

/// Sending all the time does not put the next pass off.
#[tokio::test(start_paused = true)]
async fn a_send_never_postpones_a_pass() {
    let rig = Rig::attach(Script::Ends).await;
    for _ in 0..12 {
        wait(10).await;
        rig.send().await;
    }
    assert!(rig.passes().len() >= 3, "{:?}", rig.passes());
    rig.engine.detach(&rig.id).await.expect("detach");
}

/// A pass that never ends holds up neither a pause nor a detach, is given up
/// after its time, and waits longer before each new try.
#[tokio::test(start_paused = true)]
async fn a_pass_gives_way_and_does_not_run_away() {
    let rig = Rig::attach(Script::Hangs).await;
    wait(31).await;
    assert_eq!(rig.passes(), [30]);
    let before = Instant::now();
    rig.control.pause().await.expect("quiescent");
    assert!(before.elapsed() < Duration::from_secs(1));
    wait(3600).await;
    assert_eq!(rig.passes(), [30], "nothing runs under a pause");
    rig.control.resume();
    wait(PASS.as_secs() + 1 + 2 * FIRST.as_secs()).await;
    let passes = rig.passes();
    assert_eq!(passes.len(), 3, "{passes:?}");
    assert_eq!(passes[2] - passes[1], (PASS + 2 * FIRST).as_secs());
    let before = Instant::now();
    rig.engine.detach(&rig.id).await.expect("detach");
    assert!(before.elapsed() < Duration::from_secs(1));
}

/// A reattach replaces an account that does not answer a pass, even with one
/// permit for all sync work, and the replacement gets a pass of its own.
#[tokio::test(start_paused = true)]
async fn a_reattach_does_not_wait_for_a_pass() {
    let budget = crate::scheduler::ConcurrencyBudget {
        per_account: 2,
        global: 2,
        mutation_share_num: 1,
        mutation_share_den: 2,
    };
    let rig = Rig::attach_within(Script::Hangs, budget).await;
    wait(31).await;
    assert_eq!(rig.passes(), [30]);
    let before = Instant::now();
    rig.engine.reattach(&rig.id).await.expect("reattach");
    assert!(before.elapsed() < Duration::from_secs(1));
    wait(29).await;
    assert_eq!(rig.passes().len(), 1);
    wait(2).await;
    assert_eq!(rig.passes().len(), 2);
    rig.engine.detach(&rig.id).await.expect("detach");
}

/// An account with nothing to settle is asked once, and once more after a
/// reconnect, since its replacement may differ.
#[tokio::test(start_paused = true)]
async fn an_account_without_the_door_is_left_alone() {
    let rig = Rig::attach(Script::Unsupported).await;
    wait(7200).await;
    assert_eq!(rig.passes(), [30]);
    rig.engine.reattach(&rig.id).await.expect("reattach");
    wait(7200).await;
    assert_eq!(rig.passes().len(), 2);
    rig.engine.detach(&rig.id).await.expect("detach");
}
