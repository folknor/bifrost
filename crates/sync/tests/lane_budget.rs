//! Lane-shedding and concurrency-budget math tests.
//!
//! `scheduler_priority.rs` pins lane ordering and the starvation
//! floor; these pin the two remaining scheduler-adjacent pieces:
//! bounded-lane overflow (DropOldest shedding + the shed counter) and
//! the `ConcurrencyBudget` permit arithmetic / validation the engine
//! builder relies on.

use bifrost_sync::scheduler::lanes::{LaneQueue, WorkItem, WorkKind};
use bifrost_sync::{ConcurrencyBudget, Error};
use bifrost_types::{AccountId, Priority};

fn item(tag: &str) -> WorkItem {
    WorkItem {
        account: AccountId(tag.into()),
        priority: Priority::Normal,
        kind: WorkKind::Sync,
        run: Box::new(|| {}),
    }
}

#[test]
fn lane_overflow_sheds_the_oldest_item() {
    let lane = LaneQueue::with_capacity(Priority::Normal, 2);
    lane.push(item("first"));
    lane.push(item("second"));
    assert_eq!(lane.shed_count(), 0);

    // Third push overflows: default policy DropOldest evicts "first".
    lane.push(item("third"));
    assert_eq!(lane.shed_count(), 1);

    let a = lane.try_pop().expect("one item");
    let b = lane.try_pop().expect("two items");
    assert!(lane.try_pop().is_none());
    assert_eq!(a.account, AccountId("second".into()));
    assert_eq!(b.account, AccountId("third".into()));
}

#[test]
fn lane_capacity_floor_is_one() {
    // with_capacity(_, 0) clamps to 1 rather than a zero-capacity
    // queue that would shed everything.
    let lane = LaneQueue::with_capacity(Priority::Bulk, 0);
    lane.push(item("only"));
    assert_eq!(lane.shed_count(), 0);
    assert!(lane.try_pop().is_some());
}

#[test]
fn snapshot_reports_depth() {
    let lane = LaneQueue::with_capacity(Priority::Foreground, 8);
    lane.push(item("a"));
    lane.push(item("b"));
    let snap = lane.snapshot();
    assert_eq!(snap.depth, 2);
    assert_eq!(snap.priority, Priority::Foreground);
}

#[test]
fn default_budget_reserves_a_quarter_for_mutations() {
    let budget = ConcurrencyBudget::default();
    assert_eq!(budget.per_account, 8);
    // 8 * 1/4 = 2, rounded up from an exact division.
    assert_eq!(budget.mutation_permits(), 2);
    assert_eq!(budget.sync_permits(), 6);
    budget.validate().expect("default budget is valid");
}

#[test]
fn mutation_permits_round_up_and_never_drop_below_one() {
    // ceil(5 * 1/4) = 2.
    let budget = ConcurrencyBudget {
        per_account: 5,
        global: 64,
        mutation_share_num: 1,
        mutation_share_den: 4,
    };
    assert_eq!(budget.mutation_permits(), 2);
    assert_eq!(budget.sync_permits(), 3);

    // Tiny account pool still computes the split, but validation
    // rejects it because no sync permit remains.
    let budget = ConcurrencyBudget {
        per_account: 1,
        global: 64,
        mutation_share_num: 1,
        mutation_share_den: 100,
    };
    assert_eq!(budget.mutation_permits(), 1);
    assert_eq!(budget.sync_permits(), 0);
    assert!(matches!(budget.validate(), Err(Error::InvalidConfig(_))));
}

#[test]
fn mutation_share_numerator_clamps_to_denominator() {
    // num > den would over-allocate; the accessor clamps to 100%.
    let budget = ConcurrencyBudget {
        per_account: 8,
        global: 64,
        mutation_share_num: 9,
        mutation_share_den: 4,
    };
    assert_eq!(budget.mutation_permits(), 8);
    assert_eq!(budget.sync_permits(), 0);
    assert!(matches!(budget.validate(), Err(Error::InvalidConfig(_))));
}

#[test]
fn validate_rejects_every_zero_field() {
    let base = ConcurrencyBudget::default();
    let cases = [
        ConcurrencyBudget {
            per_account: 0,
            ..base
        },
        ConcurrencyBudget {
            per_account: 1,
            ..base
        },
        ConcurrencyBudget { global: 0, ..base },
        ConcurrencyBudget {
            mutation_share_num: 0,
            ..base
        },
        ConcurrencyBudget {
            mutation_share_den: 0,
            ..base
        },
    ];
    for (idx, budget) in cases.iter().enumerate() {
        assert!(
            matches!(budget.validate(), Err(Error::InvalidConfig(_))),
            "case {idx} must be rejected"
        );
    }
}

#[test]
fn engine_capacity_rejects_invalid_delivery_queues_before_attach() {
    use bifrost_sync::{EngineConfig, InMemoryCheckpointStore, SyncEngine};
    use std::sync::Arc;

    for capacity in [0, tokio::sync::Semaphore::MAX_PERMITS + 1] {
        let mut config = EngineConfig::default();
        config.multiplexer.changes_capacity = capacity;
        let result = SyncEngine::builder(Arc::new(InMemoryCheckpointStore::new()))
            .config(config)
            .build();
        assert!(matches!(result, Err(Error::InvalidConfig(_))));
    }
}

#[test]
fn engine_capacity_checks_each_semaphore_after_splitting() {
    let limit = tokio::sync::Semaphore::MAX_PERMITS;
    let budget = ConcurrencyBudget {
        global: limit,
        per_account: limit * 2,
        mutation_share_num: 2,
        mutation_share_den: 4,
    };
    assert_eq!(budget.mutation_permits(), limit);
    budget.validate().unwrap();
    for oversized in [
        ConcurrencyBudget {
            global: limit + 1,
            ..budget
        },
        ConcurrencyBudget {
            mutation_share_num: 1,
            ..budget
        },
        ConcurrencyBudget {
            mutation_share_num: 3,
            ..budget
        },
    ] {
        assert!(matches!(oversized.validate(), Err(Error::InvalidConfig(_))));
    }
}

#[test]
fn engine_capacity_rounds_large_mutation_ratios_exactly() {
    let budget = ConcurrencyBudget {
        per_account: tokio::sync::Semaphore::MAX_PERMITS,
        mutation_share_num: u32::MAX,
        mutation_share_den: u32::MAX,
        ..Default::default()
    };
    assert_eq!(budget.mutation_permits(), budget.per_account);
    assert!(matches!(budget.validate(), Err(Error::InvalidConfig(_))));
}

#[test]
fn engine_capacity_direct_gate_caps_oversized_pools() {
    let gate = bifrost_sync::BudgetGate::new(ConcurrencyBudget {
        global: usize::MAX,
        per_account: usize::MAX,
        mutation_share_num: 1,
        mutation_share_den: 2,
    });
    gate.register(AccountId("oversized".into()));
}

#[tokio::test(start_paused = true)]
async fn engine_capacity_direct_gate_refuses_an_empty_pool_without_parking() {
    use bifrost_sync::{BudgetGate, Scheduler, SchedulerConfig};
    use std::time::Duration;

    let budget = ConcurrencyBudget {
        per_account: tokio::sync::Semaphore::MAX_PERMITS,
        mutation_share_num: u32::MAX,
        mutation_share_den: u32::MAX,
        ..Default::default()
    };
    let scheduler = Scheduler::new(SchedulerConfig::default(), BudgetGate::new(budget));
    let account = AccountId("mutation-only".into());
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        scheduler.admit(account.clone(), Priority::Normal, WorkKind::Sync),
    )
    .await
    .expect("no permit can ever be released into this pool");
    assert!(matches!(result, Err(Error::InvalidConfig(_))));
    let _permit = scheduler
        .admit(account, Priority::Normal, WorkKind::Mutation)
        .await
        .expect("the configured mutation pool remains usable");
}
