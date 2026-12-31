//! Concurrency budget.
//!
//! Two-layer `tokio::sync::Semaphore`: per-account first (so two
//! big accounts under one engine do not starve each other), global
//! second. A reserved mutation share carves out a sub-pool so a
//! 200K-flag mutation cannot peg every permit and freeze the
//! multiplexer.
//!
//! Rate-shaping (Gmail's quota-units-per-second budget) is NOT here -
//! it lives in `bifrost-net`. This gate counts concurrent operations,
//! not request rate.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use bifrost_types::AccountId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::error::Error;
use crate::scheduler::lanes::WorkKind;

/// Tunable concurrency budget.
#[derive(Debug, Clone, Copy)]
pub struct ConcurrencyBudget {
    /// Per-account permit pool. Default 8.
    pub per_account: usize,
    /// Engine-wide permit pool. Default 64.
    pub global: usize,
    /// Numerator of the per-account mutation share. Default 1.
    ///
    /// Encoded as a rational `(num, den)` so we avoid float math and
    /// avoid clippy's cast lints. Default `(1, 4)` = 25% of
    /// `per_account` reserved for mutation work, rounded up to at
    /// least 1.
    pub mutation_share_num: u32,
    /// Denominator of the per-account mutation share. Default 4.
    pub mutation_share_den: u32,
}

impl Default for ConcurrencyBudget {
    fn default() -> Self {
        Self {
            per_account: 8,
            global: 64,
            mutation_share_num: 1,
            mutation_share_den: 4,
        }
    }
}

impl ConcurrencyBudget {
    /// The engine builder returns `Error::InvalidConfig` if a field is zero
    /// or any global, sync or mutation pool falls outside Tokio's permit range.
    pub fn validate(&self) -> Result<(), Error> {
        if self.per_account < 2 {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: per_account must be >= 2",
            ));
        }
        if self.global == 0 {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: global must be > 0",
            ));
        }
        if self.mutation_share_num == 0 {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: mutation_share_num must be > 0",
            ));
        }
        if self.mutation_share_den == 0 {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: mutation_share_den must be > 0",
            ));
        }
        let mutation = self.mutation_permits();
        if mutation >= self.per_account {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: mutation share must leave at least one sync permit",
            ));
        }
        if self.global > Semaphore::MAX_PERMITS
            || mutation > Semaphore::MAX_PERMITS
            || self.per_account - mutation > Semaphore::MAX_PERMITS
        {
            return Err(Error::InvalidConfig(
                "ConcurrencyBudget: a permit pool exceeds Semaphore::MAX_PERMITS",
            ));
        }
        Ok(())
    }

    /// Number of permits carved out of `per_account` for the mutation
    /// sub-pool. Always at least 1 when `per_account >= 1`.
    ///
    /// Callers should call `validate` first; this accessor preserves
    /// the historical `max(1)` rounding for backwards compatibility
    /// with consumers that construct the struct directly.
    #[must_use]
    pub fn mutation_permits(&self) -> usize {
        if self.per_account == 0 {
            return 0;
        }
        let den = u128::from(self.mutation_share_den.max(1));
        let num = u128::from(self.mutation_share_num).min(den);
        // Saturating the product can turn a 100% share into a valid split.
        // A usize times a u32 fits in u128, and num <= den bounds the result.
        let raw = (self.per_account as u128 * num).div_ceil(den);
        usize::try_from(raw)
            .expect("share fits in per_account")
            .max(1)
    }

    /// Number of permits left in the sync (non-mutation) sub-pool.
    #[must_use]
    pub fn sync_permits(&self) -> usize {
        self.per_account.saturating_sub(self.mutation_permits())
    }
}

/// Engine-internal layered budget gate.
#[derive(Clone)]
pub struct BudgetGate {
    inner: Arc<BudgetInner>,
}

impl std::fmt::Debug for BudgetGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetGate")
            .field("budget", &self.inner.budget)
            .finish_non_exhaustive()
    }
}

struct BudgetInner {
    budget: ConcurrencyBudget,
    global: Arc<Semaphore>,
    accounts: Mutex<HashMap<AccountId, AccountPoolsEntry>>,
}

struct AccountPools {
    sync: Option<Arc<Semaphore>>,
    mutation: Option<Arc<Semaphore>>,
    retired: CancellationToken,
}

enum AccountPoolsEntry {
    Active(Arc<AccountPools>),
    // Preserve a lightweight tombstone so a stray acquire after detach does
    // not mistake this id for a never-seen account and lazily recreate pools.
    Forgotten,
}

impl AccountPools {
    fn new(budget: ConcurrencyBudget) -> Arc<Self> {
        // A direct caller can bypass validation. An empty pool can never
        // gain a permit, so distinguish it from a busy pool at construction.
        let pool = |size: usize| {
            (size > 0).then(|| Arc::new(Semaphore::new(size.min(Semaphore::MAX_PERMITS))))
        };
        Arc::new(Self {
            sync: pool(budget.sync_permits()),
            mutation: pool(budget.mutation_permits()),
            retired: CancellationToken::new(),
        })
    }

    fn retire(&self) {
        self.retired.cancel();
        for pool in self.sync.iter().chain(&self.mutation) {
            pool.close();
        }
    }
}

impl BudgetGate {
    #[must_use]
    pub fn new(budget: ConcurrencyBudget) -> Self {
        Self {
            inner: Arc::new(BudgetInner {
                budget,
                // `BudgetGate::new` is public and can be reached without the
                // builder's `ConcurrencyBudget::validate` call. Preserve the
                // constructor invariant here so a direct `global: 0` cannot
                // create a gate that blocks every acquisition forever.
                global: Arc::new(Semaphore::new(
                    budget.global.clamp(1, Semaphore::MAX_PERMITS),
                )),
                accounts: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The requested budget before the gate clamps permit counts.
    #[must_use]
    pub fn config(&self) -> ConcurrencyBudget {
        self.inner.budget
    }

    /// Ensure per-account semaphores exist for `account`. Re-registering an
    /// active account preserves its pools, including pools lazily created by
    /// an earlier direct `acquire`. Called from `SyncEngine::attach`.
    pub fn register(&self, account: AccountId) {
        let mut accounts = self.inner.accounts.lock().expect("poisoned");
        match accounts.entry(account) {
            Entry::Vacant(entry) => {
                entry.insert(AccountPoolsEntry::Active(AccountPools::new(
                    self.inner.budget,
                )));
            }
            Entry::Occupied(mut entry) => {
                if matches!(entry.get(), AccountPoolsEntry::Forgotten) {
                    entry.insert(AccountPoolsEntry::Active(AccountPools::new(
                        self.inner.budget,
                    )));
                }
            }
        }
    }

    /// Retire per-account semaphores. Called from `SyncEngine::detach` after
    /// workers have drained their granted permits. Pending acquisitions are
    /// canceled; a later `register` creates fresh pools. The tombstone remains
    /// so an acquire racing after detach cannot lazily resurrect this account.
    pub fn forget(&self, account: &AccountId) {
        let mut accounts = self.inner.accounts.lock().expect("poisoned");
        match accounts.entry(account.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(AccountPoolsEntry::Forgotten);
            }
            Entry::Occupied(mut entry) => {
                if let AccountPoolsEntry::Active(pools) = entry.get() {
                    pools.retire();
                }
                entry.insert(AccountPoolsEntry::Forgotten);
            }
        }
    }

    /// Acquire a permit. Returns a `BudgetPermit` that releases the
    /// permit on drop.
    ///
    /// `kind` picks between the sync and mutation sub-pools. The
    /// global outer permit is shared.
    pub(crate) async fn acquire(
        &self,
        account: &AccountId,
        kind: WorkKind,
    ) -> Result<BudgetPermit, Error> {
        let pools = self.account_pools(account)?;
        let inner_sem = match kind {
            WorkKind::Sync | WorkKind::PushReconcile | WorkKind::Backfill => &pools.sync,
            WorkKind::Mutation => &pools.mutation,
        }
        .clone()
        .ok_or(Error::InvalidConfig(
            "ConcurrencyBudget: requested account pool has no permits",
        ))?;
        let inner = tokio::select! {
            acquired = inner_sem.acquire_owned() => acquired
                .map_err(|_| Error::Admission(crate::AdmissionFailure::AccountPoolClosed))?,
            () = pools.retired.cancelled() => {
                return Err(Error::Admission(crate::AdmissionFailure::AccountForgotten(account.clone())));
            }
        };
        let outer = tokio::select! {
            acquired = Arc::clone(&self.inner.global).acquire_owned() => acquired
                .map_err(|_| Error::Admission(crate::AdmissionFailure::GlobalPoolClosed))?,
            () = pools.retired.cancelled() => {
                return Err(Error::Admission(crate::AdmissionFailure::AccountForgotten(account.clone())));
            }
        };
        // If both semaphore acquisition and retirement became ready together,
        // do not hand a permit from the retired generation to the caller.
        if pools.retired.is_cancelled() {
            return Err(Error::Admission(crate::AdmissionFailure::AccountForgotten(
                account.clone(),
            )));
        }
        Ok(BudgetPermit {
            _outer: outer,
            _inner: inner,
        })
    }

    fn account_pools(&self, account: &AccountId) -> Result<Arc<AccountPools>, Error> {
        let mut accounts = self
            .inner
            .accounts
            .lock()
            .map_err(|_| Error::Admission(crate::AdmissionFailure::BudgetPoisoned))?;
        match accounts.entry(account.clone()) {
            Entry::Occupied(entry) => match entry.get() {
                AccountPoolsEntry::Active(pools) => Ok(Arc::clone(pools)),
                AccountPoolsEntry::Forgotten => Err(Error::Admission(
                    crate::AdmissionFailure::AccountForgotten(account.clone()),
                )),
            },
            Entry::Vacant(entry) => {
                let pools = AccountPools::new(self.inner.budget);
                entry.insert(AccountPoolsEntry::Active(Arc::clone(&pools)));
                Ok(pools)
            }
        }
    }
}

/// Held permit; releases on drop.
pub struct BudgetPermit {
    _outer: OwnedSemaphorePermit,
    _inner: OwnedSemaphorePermit,
}

impl std::fmt::Debug for BudgetPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetPermit").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn account_waiter_does_not_hold_a_global_permit() {
        let budget = ConcurrencyBudget {
            per_account: 2,
            global: 2,
            mutation_share_num: 1,
            mutation_share_den: 2,
        };
        let gate = BudgetGate::new(budget);
        let account_a = AccountId("a".into());
        let account_b = AccountId("b".into());
        gate.register(account_a.clone());
        gate.register(account_b.clone());

        let held = gate
            .acquire(&account_a, WorkKind::Sync)
            .await
            .expect("first account permit");
        let waiting_gate = gate.clone();
        let waiting_account = account_a.clone();
        let waiter =
            tokio::spawn(
                async move { waiting_gate.acquire(&waiting_account, WorkKind::Sync).await },
            );
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Without this the permit assertion below passes vacuously if
        // the waiter never got scheduled: it has to be parked on the
        // account semaphore for "does it hold a global permit" to mean
        // anything.
        assert!(
            !waiter.is_finished(),
            "waiter must be parked on the exhausted account semaphore"
        );
        assert_eq!(
            gate.inner.global.available_permits(),
            1,
            "an account-local waiter must not consume the spare global permit"
        );
        let other = gate
            .acquire(&account_b, WorkKind::Sync)
            .await
            .expect("other account uses spare global permit");

        drop(other);
        drop(held);
        waiter
            .await
            .expect("waiter task completes")
            .expect("waiter acquires after release");
    }

    #[tokio::test]
    async fn public_constructor_floors_a_zero_global_budget() {
        let gate = BudgetGate::new(ConcurrencyBudget {
            global: 0,
            ..ConcurrencyBudget::default()
        });
        let account = AccountId("zero-global".into());

        let permit = gate
            .acquire(&account, WorkKind::Sync)
            .await
            .expect("public constructor must retain one global permit");
        drop(permit);
    }

    #[tokio::test]
    async fn register_preserves_a_lazily_created_pool() {
        let gate = BudgetGate::new(ConcurrencyBudget {
            per_account: 2,
            global: 4,
            mutation_share_num: 1,
            mutation_share_den: 2,
        });
        let account = AccountId("lazy-register".into());
        let held = gate
            .acquire(&account, WorkKind::Sync)
            .await
            .expect("first acquire lazily creates the account pools");
        gate.register(account.clone());

        let waiting_gate = gate.clone();
        let waiting_account = account.clone();
        let waiter =
            tokio::spawn(
                async move { waiting_gate.acquire(&waiting_account, WorkKind::Sync).await },
            );
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter.is_finished(),
            "register must not replace a pool with a permit still held"
        );

        drop(held);
        waiter
            .await
            .expect("waiter task")
            .expect("the preserved pool releases its permit");
    }

    #[tokio::test]
    async fn forget_cancels_pending_acquires_and_blocks_stray_recreation() {
        let gate = BudgetGate::new(ConcurrencyBudget {
            per_account: 2,
            global: 1,
            mutation_share_num: 1,
            mutation_share_den: 2,
        });
        let account = AccountId("forgotten-account".into());
        gate.register(account.clone());
        let global_held = Arc::clone(&gate.inner.global)
            .acquire_owned()
            .await
            .expect("hold the only global permit");

        let waiting_gate = gate.clone();
        let waiting_account = account.clone();
        let waiter =
            tokio::spawn(
                async move { waiting_gate.acquire(&waiting_account, WorkKind::Sync).await },
            );
        let pools = gate.account_pools(&account).expect("registered pools");
        let sync = pools.sync.as_ref().expect("configured sync pool");
        for _ in 0..8 {
            if sync.available_permits() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sync.available_permits(),
            0,
            "the waiter must hold the account permit while it waits globally"
        );

        gate.forget(&account);
        for _ in 0..8 {
            if waiter.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            waiter.is_finished(),
            "forget must cancel an acquisition waiting on the global pool"
        );
        assert!(
            matches!(waiter.await.expect("waiter task"),
                Err(Error::Admission(crate::AdmissionFailure::AccountForgotten(ref id))) if id == &account),
            "a retired account acquisition is refused"
        );
        assert!(
            matches!(gate.acquire(&account, WorkKind::Sync).await,
                Err(Error::Admission(crate::AdmissionFailure::AccountForgotten(ref id))) if id == &account),
            "a stray acquire after forget must not recreate account pools"
        );

        drop(global_held);
        gate.register(account.clone());
        let permit = gate
            .acquire(&account, WorkKind::Sync)
            .await
            .expect("reattaching explicitly registers fresh pools");
        drop(permit);
    }
}
