//! Engine-wide monotonic throttle deadlines and declaration-based lookup.

#[cfg(test)]
use bifrost_types::ThrottleScope;
use bifrost_types::{AccountError, AccountId, ThrottleKey};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

/// Throttle deadlines live on the SAME clock as the timers that retire them.
///
/// Every engine wait site parks a throttle deadline as a
/// `tokio::time::sleep`, so a bucket holding `SystemTime` deadlines is read on
/// a different clock from the timer that pays them off. The two agree only
/// where tokio's clock is the system one. Under `start_paused` they do not:
/// the sleep returns with wall time unmoved, the wait site re-derives the
/// full remaining wait, and the re-check loop spins forever without ever
/// making progress - which is exactly what blocked a hermetic test of the
/// deferral. `tokio::time::Instant::now()` falls back to the system clock
/// when no tokio clock is in force, so production behaviour is unchanged.
///
/// Nothing here is durable: the bucket is one in-memory `Arc<ThrottleBucket>` per
/// `SyncEngine`, never serialized, never checkpointed, and dropped with the
/// engine. A monotonic instant is therefore safe - it never has to survive a
/// process. [`ThrottleBucket::observe`] resolves a provider `RetryHint` to a
/// remaining duration and immediately anchors it to `Instant::now()`.
/// Recovery repairs use the returned deadline for local pacing so their
/// wait and the shared holds start at the same instant.
use tokio::time::Instant;

/// Engine-scope throttle bucket. Records "do not drive work for this
/// key before `wait_until`" deadlines and answers "how long should I
/// pause work that maps to this key now?".
///
/// One deadline map per `SyncEngine`, shared by every attached account through
/// a slot-fenced view.
/// `Budget` keys cross account boundaries by design: a key names a
/// provider budget, and every account whose work is charged to it pauses
/// on it. `Owner`, `Folder` and `Account` keys are per-account. Detach does not
/// erase deadlines: a new attachment of the same account still honors the
/// provider hold until it expires.
/// A retired slot cannot add account or resource deadlines. Explicit provider
/// budgets remain recordable after retirement because they name the server
/// limit independently of the slot.
///
/// A budget reaches an account by DECLARATION: a wait site asks
/// `Account::throttle_keys` what its work consumes and looks each returned
/// key up literally ([`throttle_wait`]), so an account that has never
/// failed still sees the first deadline a sibling records.
///
/// Deadlines are `tokio::time::Instant` - see the clock note at the top of
/// this module. They are in-memory only; nothing persists a throttle wait.
///
/// One of three places a provider deadline can land, deliberately not merged:
/// each enforces a different decision. This bucket decides when ENGINE work
/// sharing an account, resource or budget is scheduled again. bifrost-net's
/// `SharedHold` decides whether a matching WIRE request may dispatch at all,
/// including direct consumer calls and other accounts on the same Net (and a
/// net `LocalHold` is translated as operation-only pacing so its deadline is
/// not recorded here twice). `PushAskAdmission::refused_until` decides whether
/// a fresh push subscription ask may take the account's slot after an
/// account-wide refusal, including one that arrived after detach, when a
/// retired attachment may no longer write account holds here (a refusal's
/// budget holds land here and are read back through declarations). They can hold the same instant; reading
/// one in place of another would lose a decision.
#[derive(Debug, Default)]
pub struct ThrottleBucket {
    waits: std::sync::Arc<std::sync::Mutex<HashMap<ThrottleKey, Instant>>>,
    recording_slot: Option<tokio_util::sync::CancellationToken>,
}

impl ThrottleBucket {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Give one attachment a recording fence while retaining provider holds.
    pub(crate) fn for_slot(&self, retirement: tokio_util::sync::CancellationToken) -> Self {
        Self {
            waits: std::sync::Arc::clone(&self.waits),
            recording_slot: Some(retirement),
        }
    }

    /// End attachment recording after its owned teardown, independently of
    /// worker cancellation. Serialize with record so no write crosses retirement.
    pub(crate) fn retire(&self) {
        if let Ok(_waits) = self.waits.lock()
            && let Some(retirement) = &self.recording_slot
        {
            retirement.cancel();
        }
    }

    /// Observe every error leg and return the longest local pacing deadline.
    pub fn observe(&self, account: &AccountId, error: &AccountError) -> Option<Instant> {
        let now = Instant::now();
        let wall = SystemTime::now();
        error
            .throttle_holds()
            .into_iter()
            .map(|(target, hint)| {
                // A hint anchored at its response (`RetryHint::Until`) keeps
                // its own deadline, so a late observation waits only what is
                // left of it; the relative forms anchor at this one sample.
                let deadline = hint.deadline(wall, now);
                if let Some(key) = hold_key(target, account) {
                    self.record_resolved(key, deadline);
                }
                deadline
            })
            .max()
    }

    /// Record a wait-until deadline for `key`. If a wait already
    /// exists, the later of the two deadlines wins (a stricter throttle
    /// from a parallel response should not shorten an earlier one).
    pub fn record(&self, key: ThrottleKey, wait_until: Instant) {
        // Direct callers can supply an instant that bypassed hint resolution.
        let deadline =
            bifrost_types::RetryHint::Until(wait_until).deadline(SystemTime::now(), Instant::now());
        self.record_resolved(key, wait_until.min(deadline));
    }

    fn record_resolved(&self, key: ThrottleKey, wait_until: Instant) {
        let Ok(mut waits) = self.waits.lock() else {
            return;
        };
        // An enterprise user expects an already observed 429 to survive a
        // reconnect, so retirement never erases existing deadlines. But an
        // AccountId can now name a different attachment: a retired request
        // cannot add or extend that attachment's account/resource holds.
        // Explicit provider budgets name a stable server limit independently
        // of the attachment and remain shareable even from a late response.
        if !matches!(&key, ThrottleKey::Budget(_))
            && self
                .recording_slot
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return;
        }
        Self::insert(&mut waits, key, wait_until);
    }

    fn insert(waits: &mut HashMap<ThrottleKey, Instant>, key: ThrottleKey, wait_until: Instant) {
        waits
            .entry(key)
            .and_modify(|existing| {
                if wait_until > *existing {
                    *existing = wait_until;
                }
            })
            .or_insert(wait_until);
    }

    /// Return the remaining wait for `key` at `now`. `None` means no
    /// throttle applies (or the recorded deadline has expired).
    #[must_use]
    pub fn wait_for(&self, key: &ThrottleKey, now: Instant) -> Option<Duration> {
        let until = *self.waits.lock().ok()?.get(key)?;
        until.checked_duration_since(now).filter(|d| !d.is_zero())
    }

    /// Longest remaining wait that applies to `account` as a whole at
    /// `now`: the account's own `Account` key. `Owner`, `Folder` and `Budget` keys
    /// are deliberately excluded - they hold one mailbox's work, never the
    /// whole account, and reach the work they hold through the keys the
    /// account declares for it ([`throttle_wait`]).
    #[must_use]
    pub fn wait_for_account(&self, account: &AccountId, now: Instant) -> Option<Duration> {
        self.wait_for(&ThrottleKey::Account(account.clone()), now)
    }

    /// Drop expired entries. Called opportunistically by the engine
    /// (e.g. between work items) to keep the map small.
    pub fn cleanup_expired(&self, now: Instant) {
        if let Ok(mut waits) = self.waits.lock() {
            waits.retain(|_, until| *until > now);
        }
    }
}

/// Resolve the `ThrottleKey` a `ThrottleScope` maps to, given the
/// identities the classified error actually carries. Mailbox scope never
/// falls back to the account key: an account key is wider than the
/// producer's throttle.
///
/// - `CurrentOperation` never enters the bucket (per-call hint).
/// - `ScopedResource` uses an Owner scope as a principal key and a native Mailbox
///   or Folder/FolderType cursor scope as a canonical folder key. A missing
///   identity remains local to the current operation.
/// - `Account` uses the account key.
///
/// A throttle that spans accounts is a stamped and declared budget, never a
/// scope. An error that stamps budgets never reaches here:
/// `AccountError::throttle_holds` records exactly the stamped budgets instead.
///
/// The mailbox rule is deliberate. Widening a per-mailbox 429 to the account
/// key converts one mailbox's
/// throttle into an account-wide stall, so a mailbox scope whose error names no
/// mailbox stays operation-local instead. Do not "complete" the match by
/// giving it an account fallback.
///
/// `Account`-keyed deadlines also deliberately survive a detach until they
/// expire. They describe the stable account IDENTITY, not the connection
/// incarnation, so clearing them on detach would let a detach-plus-reattach
/// bypass a provider wait. Growth is bounded by expiry pruning.
#[must_use]
#[cfg(test)]
pub(crate) fn resolve_throttle_key(
    scope: ThrottleScope,
    account: &AccountId,
    error: &AccountError,
) -> Option<ThrottleKey> {
    let error = error
        .clone()
        .into_builder()
        .with_throttle(|throttle| throttle.scope = Some(scope))
        .try_build()
        .unwrap();
    error
        .throttle_holds()
        .into_iter()
        .find_map(|(target, _)| hold_key(target, account))
}

/// The one mapping from a provider-side hold target to the engine bucket key.
/// `CurrentOperation` (and any future target) paces only the observer, so it
/// enters no shared bucket.
fn hold_key(target: bifrost_types::HoldTarget, account: &AccountId) -> Option<ThrottleKey> {
    match target {
        bifrost_types::HoldTarget::Account => Some(ThrottleKey::Account(account.clone())),
        bifrost_types::HoldTarget::Owner(owner) => Some(ThrottleKey::Owner {
            account: account.clone(),
            owner,
        }),
        bifrost_types::HoldTarget::Folder(folder) => Some(ThrottleKey::Folder {
            account: account.clone(),
            folder,
        }),
        bifrost_types::HoldTarget::Budget(budget) => Some(ThrottleKey::Budget(budget)),
        _ => None,
    }
}

/// Longest account-wide throttle wait currently pending for `account`,
/// pruning expired deadlines on the way. `None` when the account may
/// drive work now, including when the mutex is poisoned.
///
/// Deliberately takes no `now`: there is exactly one correct answer for an
/// engine wait site - the timer clock's notion of now - and letting each
/// caller supply one is how the wrong clock got read in the first place.
/// Tests that need an explicit instant use `ThrottleBucket::wait_for_account`
/// directly.
#[must_use]
pub(crate) fn account_throttle_wait(
    bucket: &ThrottleBucket,
    account: &AccountId,
) -> Option<Duration> {
    throttle_wait(bucket, account, &[])
}

/// Longest pending wait for work that consumes `declared` (the keys
/// `Account::throttle_keys` named for it) on `account`: the account-wide
/// wait plus every declared key, each looked up LITERALLY. A declared
/// shared key is consulted directly rather than through the membership
/// index, so an account that has never failed still sees the first deadline
/// a sibling records under it - which is the whole reason declarations
/// exist. Same clock and poison rules as [`account_throttle_wait`].
#[must_use]
pub(crate) fn throttle_wait(
    bucket: &ThrottleBucket,
    account: &AccountId,
    declared: &[ThrottleKey],
) -> Option<Duration> {
    let now = Instant::now();
    bucket.cleanup_expired(now);
    let declared_wait = declared.iter().filter_map(|key| bucket.wait_for(key, now));
    bucket
        .wait_for_account(account, now)
        .into_iter()
        .chain(declared_wait)
        .max()
}

#[cfg(test)]
#[path = "throttle_tests.rs"]
mod tests;
