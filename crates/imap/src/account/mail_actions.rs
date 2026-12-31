//! Direct mail mutations and composed thread actions over the shared mutation engine.

use super::containers::folder_from_container;
use super::message_targets::{
    ThreadScope, group_by_folder, is_native_thread, resolve_thread_members, resolved_targets,
};
use super::mutate::MutationKind;
use super::{DecodedObjectId, ImapAccount};
use crate::types::{Flag, MailboxName};
use bifrost_types::container::{ContainerId, FolderRole, MutationTarget};
use bifrost_types::hydration::Importance;
use bifrost_types::ids::ThreadId;
use bifrost_types::{
    AccountError, AccountFuture, AccountOperation, Application, ErrorScope, PartialCommitBuilder,
    PrimaryLeg, StepEffect, StepReplay, StepTargets, TargetRef, TargetRole,
};

/// One per-folder effect a direct PIM write committed.
/// Preserve submitted source identities: an enterprise client correlates partial
/// changes with the exact handles it supplied, including legacy spellings.
pub(super) struct FolderEffect {
    ids: Vec<bifrost_types::ObjectId>,
    effect: StepEffect,
    destination: Option<MailboxName>,
}

/// Typed progress of the per-folder helpers (`copy_messages`,
/// `delete_messages`, `set_flag`) and the inner forms of the composed
/// operations. Never a record: each public operation attaches exactly once,
/// through `folder_progress_error`. `stage` is the write leg in flight when
/// `error` happened (`None` for a preflight or local refusal, which is an
/// effectless primary); folders never attempted appear nowhere.
pub(super) struct FolderProgress {
    done: Vec<FolderEffect>,
    error: AccountError,
    stage: Option<StepEffect>,
    targets: StepTargets,
    siblings: Vec<(AccountError, StepTargets, Option<StepEffect>)>,
    /// Filled only when every failure is a send-marker refusal: exactly these
    /// messages were left alone and every other target was handled.
    withheld: Vec<DecodedObjectId>,
}

impl FolderProgress {
    /// Report the failures of another leg or window beside this one's.
    fn absorb(&mut self, other: Self) {
        self.siblings
            .push((other.error, other.targets, other.stage));
        self.siblings.extend(other.siblings);
    }
}

impl From<AccountError> for FolderProgress {
    fn from(error: AccountError) -> Self {
        Self {
            done: Vec::new(),
            error,
            stage: None,
            targets: StepTargets::unknown(),
            siblings: Vec::new(),
            withheld: Vec::new(),
        }
    }
}

fn folder_effect_targets(effect: &FolderEffect) -> StepTargets {
    let mut refs: Vec<_> = effect
        .ids
        .iter()
        .map(|id| {
            TargetRef::new(
                if effect.destination.is_some() {
                    TargetRole::Source
                } else {
                    TargetRole::Subject
                },
                ErrorScope::Message { id: id.clone() },
            )
        })
        .collect();
    if let Some(destination) = &effect.destination {
        refs.push(TargetRef::new(
            TargetRole::Destination,
            ErrorScope::Cursor(super::folder_scope(destination)),
        ));
        StepTargets::at_least(refs)
    } else {
        StepTargets::complete(refs)
    }
}

pub(super) fn folder_progress_error(progress: FolderProgress) -> AccountError {
    let FolderProgress {
        done,
        error,
        stage,
        targets,
        siblings,
        withheld: _,
    } = progress;
    // Nothing committed: only an uncertain write leg is worth a record (it
    // may have applied); a refusal or an effectless preflight failure is the
    // plain leaf.
    if done.is_empty()
        && siblings.iter().all(|(error, _, stage)| {
            stage.is_none() || Application::from_leaf(error) != Application::Uncertain
        })
        && (stage.is_none() || Application::from_leaf(&error) != Application::Uncertain)
    {
        return error;
    }
    let primary = stage.map_or_else(
        || PrimaryLeg::effectless(targets.clone()),
        |effect| {
            PrimaryLeg::new(
                effect,
                targets.clone(),
                folder_replay(effect),
                Application::from_leaf(&error),
            )
        },
    );
    let mut record = PartialCommitBuilder::new(primary);
    for (error, targets, effect) in siblings {
        record.failed_sibling(
            effect,
            targets,
            effect.map_or(StepReplay::Repeatable, folder_replay),
            if effect.is_some() {
                Application::from_leaf(&error)
            } else {
                Application::NotApplicable
            },
            error,
        );
    }
    for effect in done {
        record.committed(
            effect.effect,
            folder_effect_targets(&effect),
            folder_replay(effect.effect),
        );
    }
    super::mutate::finish_partial(error, record)
}

/// Replay judgment for a direct PIM folder effect: a replayed COPY makes a
/// second copy at the destination (`Blocking`); STORE on an expunged UID,
/// UID EXPUNGE of absent UIDs and re-applied flags are no-ops (`Repeatable`).
fn folder_replay(effect: StepEffect) -> StepReplay {
    if effect == StepEffect::Copied {
        StepReplay::Blocking
    } else {
        StepReplay::Repeatable
    }
}

pub(crate) fn add_to_container(
    account: ImapAccount,
    target: MutationTarget,
    container: ContainerId,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        add_to_container_inner(&account, target, container, MutationKind::Copy)
            .await
            .map(|_| ())
            .map_err(folder_progress_error)
    })
}

async fn add_to_container_inner(
    account: &ImapAccount,
    target: MutationTarget,
    container: ContainerId,
    kind: fn(MailboxName) -> MutationKind,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    account.capabilities.pim_methods.gate(
        AccountOperation::AddToContainer,
        bifrost_types::Protocol::Imap,
    )?;
    let destination = folder_from_container(
        &account.dav_scopes,
        &container,
        AccountOperation::AddToContainer,
    )?;
    // Members already in the destination are not copied into it again.
    let ids = resolved_targets(
        account,
        &target,
        ThreadScope::Except(&destination),
        AccountOperation::AddToContainer,
    )
    .await?;
    if ids.is_empty() && is_native_thread(&target) {
        return Ok(Vec::new());
    }
    copy_messages(
        account,
        ids,
        &destination,
        kind,
        AccountOperation::AddToContainer,
    )
    .await
}

pub(crate) fn remove_from_container(
    account: ImapAccount,
    target: MutationTarget,
    container: ContainerId,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        remove_from_container_inner(&account, target, container, &[])
            .await
            .map(|_| ())
            .map_err(folder_progress_error)
    })
}

async fn remove_from_container_inner(
    account: &ImapAccount,
    target: MutationTarget,
    container: ContainerId,
    withheld: &[DecodedObjectId],
) -> Result<Vec<FolderEffect>, FolderProgress> {
    account.capabilities.pim_methods.gate(
        AccountOperation::RemoveFromContainer,
        bifrost_types::Protocol::Imap,
    )?;
    let source = folder_from_container(
        &account.dav_scopes,
        &container,
        AccountOperation::RemoveFromContainer,
    )?;
    let ids = resolved_targets(
        account,
        &target,
        ThreadScope::Only(&source),
        AccountOperation::RemoveFromContainer,
    )
    .await?
    .into_iter()
    .filter(|id| id.folder == source)
    .collect::<Vec<_>>();
    if ids.is_empty() {
        // A conversation with no current member in this folder is already
        // out of it, which is the result an enterprise user asked removal to
        // achieve. A snapshot handle naming another folder stays a refusal.
        if is_native_thread(&target) {
            return Ok(Vec::new());
        }
        return Err(super::error::unsupported(AccountOperation::RemoveFromContainer).into());
    }
    delete_messages(
        account,
        without(ids, withheld),
        AccountOperation::RemoveFromContainer,
    )
    .await
}

/// What the removal leg of a move may take: never a message the copy leg left
/// alone. Its marker can be gone by the time removal looks, and removing it
/// then would delete the only copy.
fn without(ids: Vec<DecodedObjectId>, withheld: &[DecodedObjectId]) -> Vec<DecodedObjectId> {
    ids.into_iter()
        .filter(|id| {
            !withheld.iter().any(|kept| {
                kept.folder == id.folder && kept.uidvalidity == id.uidvalidity && kept.uid == id.uid
            })
        })
        .collect()
}

/// The copy leg of a move: its committed effects, and the refusals that do not
/// stop the removal leg. A user who deletes a conversation with a scheduled
/// reply expects the rest of it to go and to be told what stayed. Stopping
/// instead leaves copies in Trash beside a conversation nobody can delete, and
/// adds more copies at every try. JMAP finishes the other members too.
fn copied_leg(
    copied: Result<Vec<FolderEffect>, FolderProgress>,
) -> Result<(Vec<FolderEffect>, Option<FolderProgress>), FolderProgress> {
    match copied {
        Ok(done) => Ok((done, None)),
        Err(mut refused) if !refused.withheld.is_empty() => {
            Ok((std::mem::take(&mut refused.done), Some(refused)))
        }
        Err(failure) => Err(failure),
    }
}

fn finish_move(
    mut done: Vec<FolderEffect>,
    refused: Option<FolderProgress>,
    removed: Result<Vec<FolderEffect>, FolderProgress>,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    let mut failure = match (removed, refused) {
        (Ok(next), None) => {
            done.extend(next);
            return Ok(done);
        }
        (Ok(next), Some(refused)) => {
            done.extend(next);
            refused
        }
        (Err(mut failure), refused) => {
            done.append(&mut failure.done);
            if let Some(refused) = refused {
                failure.absorb(refused);
            }
            failure
        }
    };
    failure.done = done;
    Err(failure)
}

pub(crate) fn set_keyword(
    account: ImapAccount,
    target: MutationTarget,
    keyword: bifrost_types::Flag,
    value: bool,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        account
            .capabilities
            .pim_methods
            .gate(AccountOperation::SetKeyword, bifrost_types::Protocol::Imap)?;
        let flag = imap_flag_for_keyword(keyword.as_str());
        super::mutate::admit_flag(&flag, AccountOperation::SetKeyword)?;
        let ids = resolved_targets(
            &account,
            &target,
            ThreadScope::Account,
            AccountOperation::SetKeyword,
        )
        .await?;
        set_flag(&account, ids, flag, value, AccountOperation::SetKeyword)
            .await
            .map(|_| ())
            .map_err(folder_progress_error)
    })
}

pub(crate) fn set_is_read(
    account: ImapAccount,
    target: MutationTarget,
    is_read: bool,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        account
            .capabilities
            .pim_methods
            .gate(AccountOperation::SetIsRead, bifrost_types::Protocol::Imap)?;
        let ids = resolved_targets(
            &account,
            &target,
            ThreadScope::Account,
            AccountOperation::SetIsRead,
        )
        .await?;
        set_flag(
            &account,
            ids,
            Flag::Seen,
            is_read,
            AccountOperation::SetIsRead,
        )
        .await
        .map(|_| ())
        .map_err(folder_progress_error)
    })
}

pub(crate) fn set_importance(
    account: ImapAccount,
    target: MutationTarget,
    level: Importance,
) -> AccountFuture<Result<(), AccountError>> {
    // IMAP has no native importance field; map onto the `$important`
    // keyword. Exclusive: `High` sets it, `Normal`/`Low` clear it - one
    // STORE op, never an expand-into-two.
    Box::pin(async move {
        account.capabilities.pim_methods.gate(
            AccountOperation::SetImportance,
            bifrost_types::Protocol::Imap,
        )?;
        let important = importance_sets_important_keyword(level);
        let ids = resolved_targets(
            &account,
            &target,
            ThreadScope::Account,
            AccountOperation::SetImportance,
        )
        .await?;
        set_flag(
            &account,
            ids,
            imap_flag_for_keyword(IMPORTANCE_KEYWORD),
            important,
            AccountOperation::SetImportance,
        )
        .await
        .map(|_| ())
        .map_err(folder_progress_error)
    })
}

pub(super) const IMPORTANCE_KEYWORD: &str = "$important";

/// IMAP's two-valued importance mapping: `High` sets the importance
/// keyword, `Normal`/`Low` clear it.
fn importance_sets_important_keyword(level: Importance) -> bool {
    matches!(level, Importance::High)
}

pub(crate) fn move_thread(
    account: ImapAccount,
    thread: ThreadId,
    target: ContainerId,
    source: Option<ContainerId>,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        move_thread_inner(&account, thread, target, source)
            .await
            .map(|_| ())
            .map_err(folder_progress_error)
    })
}

async fn move_thread_inner(
    account: &ImapAccount,
    thread: ThreadId,
    target: ContainerId,
    source: Option<ContainerId>,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    if is_native_thread(&MutationTarget::Thread(thread.clone())) {
        return move_native_thread(account, &thread, target, source).await;
    }
    let kind = copy_kind(source.is_some());
    let copied = add_to_container_inner(
        account,
        MutationTarget::Thread(thread.clone()),
        target,
        kind,
    )
    .await;
    let (done, refused) = copied_leg(copied)?;
    let withheld = refused.as_ref().map_or(&[][..], |leg| &leg.withheld);
    let removed = match source {
        Some(source) => {
            remove_from_container_inner(account, MutationTarget::Thread(thread), source, withheld)
                .await
        }
        None => Ok(Vec::new()),
    };
    finish_move(done, refused, removed)
}

/// Filing a retired draft with its conversation is allowed, as with MOVE.
/// Without a source to leave, the action is a plain copy.
fn copy_kind(moving: bool) -> fn(MailboxName) -> MutationKind {
    if moving {
        MutationKind::MoveCopy
    } else {
        MutationKind::Copy
    }
}

/// Move an account-scoped native conversation. The removal set (members in
/// `source`) is resolved BEFORE the copy set (members anywhere but `target`),
/// and both before any write: a message present in the source at the first
/// search is still visible to the second, so nothing is removed from the
/// source that was not also copied, even if a reply arrives mid-move.
async fn move_native_thread(
    account: &ImapAccount,
    thread: &ThreadId,
    target: ContainerId,
    source: Option<ContainerId>,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    account.capabilities.pim_methods.gate(
        AccountOperation::AddToContainer,
        bifrost_types::Protocol::Imap,
    )?;
    let destination = folder_from_container(
        &account.dav_scopes,
        &target,
        AccountOperation::AddToContainer,
    )?;
    let kind = copy_kind(source.is_some());
    let removal = match source {
        Some(source) => {
            account.capabilities.pim_methods.gate(
                AccountOperation::RemoveFromContainer,
                bifrost_types::Protocol::Imap,
            )?;
            let source = folder_from_container(
                &account.dav_scopes,
                &source,
                AccountOperation::RemoveFromContainer,
            )?;
            resolve_thread_members(
                account,
                thread,
                ThreadScope::Only(&source),
                AccountOperation::RemoveFromContainer,
            )
            .await?
        }
        None => Vec::new(),
    };
    let copies = resolve_thread_members(
        account,
        thread,
        ThreadScope::Except(&destination),
        AccountOperation::AddToContainer,
    )
    .await?;
    // Either leg sends nothing for an empty set.
    let copied = copy_messages(
        account,
        copies,
        &destination,
        kind,
        AccountOperation::AddToContainer,
    )
    .await;
    let (done, refused) = copied_leg(copied)?;
    let withheld = refused.as_ref().map_or(&[][..], |leg| &leg.withheld);
    let removed = delete_messages(
        account,
        without(removal, withheld),
        AccountOperation::RemoveFromContainer,
    )
    .await;
    finish_move(done, refused, removed)
}

pub(crate) fn delete_thread(
    account: ImapAccount,
    thread: ThreadId,
    current: Option<ContainerId>,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        super::containers::reconcile_if_stale(&account, AccountOperation::BulkMove).await?;
        if let Some(current) = current {
            let folder =
                folder_from_container(&account.dav_scopes, &current, AccountOperation::BulkMove)?;
            // Ruling: a folder whose OWN role is Trash deletes in place, not
            // only the account's resolved Trash. An Outlook user emptying an
            // item from anything shown as Deleted Items expects it gone: a
            // second Trash-like personal folder, and a shared mailbox's own
            // Trash, which must delete in that mailbox and never be moved
            // across into the user's personal Trash. The single resolver still
            // picks the move TARGET below; this test only decides in-place.
            if account.folders.own_role(&folder) == Some(FolderRole::Trash) {
                return remove_from_container_inner(
                    &account,
                    MutationTarget::Thread(thread),
                    current,
                    &[],
                )
                .await
                .map(|_| ())
                .map_err(folder_progress_error);
            }
            let trash = account
                .folders
                .role_folder(FolderRole::Trash)
                .ok_or_else(|| {
                    super::error::unsupported_with_reason(
                        AccountOperation::BulkMove,
                        bifrost_types::UnsupportedReason::MissingMailboxRole,
                    )
                })?;
            return move_thread_inner(
                &account,
                thread,
                ContainerId(trash.account_id()),
                Some(current),
            )
            .await
            .map(|_| ())
            .map_err(folder_progress_error);
        }
        let trash = account
            .folders
            .role_folder(FolderRole::Trash)
            .ok_or_else(|| {
                super::error::unsupported_with_reason(
                    AccountOperation::BulkMove,
                    bifrost_types::UnsupportedReason::MissingMailboxRole,
                )
            })?;
        move_thread_inner(&account, thread, ContainerId(trash.account_id()), None)
            .await
            .map(|_| ())
            .map_err(folder_progress_error)
    })
}

async fn copy_messages(
    account: &ImapAccount,
    ids: Vec<DecodedObjectId>,
    destination: &MailboxName,
    kind: fn(MailboxName) -> MutationKind,
    op: AccountOperation,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    result_mutation(
        account,
        ids,
        kind(destination.clone()),
        StepEffect::Copied,
        Some(destination.clone()),
        op,
    )
    .await
}

pub(super) async fn delete_messages(
    account: &ImapAccount,
    ids: Vec<DecodedObjectId>,
    op: AccountOperation,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    result_mutation(
        account,
        ids,
        super::mutate::MutationKind::Destroy,
        StepEffect::Deleted,
        None,
        op,
    )
    .await
}

async fn set_flag(
    account: &ImapAccount,
    ids: Vec<DecodedObjectId>,
    flag: Flag,
    value: bool,
    op: AccountOperation,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    let flags = bifrost_types::FlagSet::from([flag.to_string()]);
    let flags = if value {
        bifrost_types::FlagOp::Add(flags)
    } else {
        bifrost_types::FlagOp::Remove(flags)
    };
    result_mutation(
        account,
        ids,
        super::mutate::MutationKind::Flags(flags),
        StepEffect::Updated,
        None,
        op,
    )
    .await
}

/// The engine owns admission and wire truth; this adapter only projects its
/// per-item answers into the PIM Result and the composed operation's record.
/// Outlook users expect a partial change to remain visible even when another
/// member conflicts. Keep every settled answer in the failing window, then
/// stop before attempting another window or folder. A window whose only
/// failures are send-marker refusals does not stop the rest.
async fn result_mutation(
    account: &ImapAccount,
    ids: Vec<DecodedObjectId>,
    kind: super::mutate::MutationKind,
    effect: StepEffect,
    destination: Option<MailboxName>,
    op: AccountOperation,
) -> Result<Vec<FolderEffect>, FolderProgress> {
    use bifrost_types::{ItemOutcome, TransmissionState};

    let mut done = Vec::new();
    let mut refused: Option<FolderProgress> = None;
    for (folder, ids) in group_by_folder(ids) {
        for window in ids.chunks(account.config.mutation_batch_size.max(1)) {
            let (outcomes, marked_deleted) = match super::mutate::result_folder_mutation(
                account,
                &folder,
                window.to_vec(),
                &kind,
                op,
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    let mut failure = FolderProgress::from(error);
                    failure.done = done;
                    failure.targets = super::mutate::folder_targets(&folder, TargetRole::Subject);
                    if let Some(refused) = refused {
                        failure.absorb(refused);
                    }
                    return Err(failure);
                }
            };
            // The destroy engine supplies exactly the subset whose STORE
            // landed but EXPUNGE failed. Never infer it from the error kind.
            // The engine keys it by selection and UIDVALIDITY only, and it
            // admitted wire ids of the account's own view alone: an id of
            // another view (or a historical one of unknown view) naming the
            // same UID was refused, so it must not be reported as stored.
            let view = account.wire_view();
            let stored =
                |id: &DecodedObjectId, epoch: &super::mutate::DestroyEpoch, uids: &[u32]| {
                    (id.held.is_some() || id.view == Some(view))
                        && (id.held, id.uidvalidity) == *epoch
                        && uids.contains(&id.uid.get())
                };
            for (epoch, uids) in &marked_deleted {
                done.push(FolderEffect {
                    ids: window
                        .iter()
                        .filter(|id| stored(id, epoch, uids))
                        .map(|id| id.id.clone())
                        .collect(),
                    effect: StepEffect::MarkedDeleted,
                    destination: None,
                });
            }
            let mut failure: Option<FolderProgress> = None;
            // `None` once a failure is anything but a marker refusal.
            let mut withheld = Some(Vec::new());
            let mut succeeded = Vec::new();
            for outcome in outcomes {
                let (item, error) = match outcome {
                    ItemOutcome::Succeeded(success) => {
                        // A missing UID satisfied the request without a
                        // write. No copy or deletion belongs in the record.
                        if success.output == bifrost_types::MutationSuccess::Applied {
                            succeeded.push(success.item);
                        }
                        continue;
                    }
                    ItemOutcome::Failed(failed) => (failed.item, failed.error),
                    ItemOutcome::Uncertain(uncertain) => (uncertain.item, uncertain.error),
                };
                let id = window
                    .iter()
                    .find(|id| id.id.0 == item.0)
                    .expect("engine answers under submitted identity");
                if !super::mutate::is_marker_refusal(&error) {
                    withheld = None;
                } else if let Some(withheld) = &mut withheld {
                    withheld.push(id.clone());
                }
                let expunge_failed = marked_deleted
                    .iter()
                    .any(|(epoch, uids)| stored(id, epoch, uids));
                let stage = if expunge_failed {
                    Some(StepEffect::Deleted)
                } else if matches!(
                    error.chain().iter().find_map(|cause| match cause {
                        bifrost_types::Cause::Attempt(attempt) => Some(attempt.transmission_state),
                        _ => None,
                    }),
                    Some(TransmissionState::Acknowledged | TransmissionState::InFlight)
                ) || Application::from_leaf(&error) == Application::Uncertain
                {
                    Some(if effect == StepEffect::Deleted {
                        StepEffect::MarkedDeleted
                    } else {
                        effect
                    })
                } else {
                    None
                };
                let targets = folder_effect_targets(&FolderEffect {
                    ids: vec![id.id.clone()],
                    effect,
                    destination: destination.clone(),
                });
                if let Some(failure) = &mut failure {
                    failure.siblings.push((error, targets, stage));
                } else {
                    failure = Some(FolderProgress {
                        done: Vec::new(),
                        error,
                        stage,
                        targets,
                        siblings: Vec::new(),
                        withheld: Vec::new(),
                    });
                }
            }
            // Preserve the selected epoch and aggregate one committed effect
            // per epoch/window, including successes beside a MODIFIED refusal.
            let mut epochs = std::collections::BTreeMap::<_, Vec<_>>::new();
            for item in succeeded {
                let id = window
                    .iter()
                    .find(|id| id.id.0 == item.0)
                    .expect("engine answers under submitted identity");
                epochs
                    .entry((id.held, id.uidvalidity))
                    .or_default()
                    .push(id.id.clone());
            }
            for ids in epochs.into_values() {
                done.push(FolderEffect {
                    ids,
                    effect,
                    destination: destination.clone(),
                });
            }
            let Some(mut failure) = failure else {
                continue;
            };
            let Some(withheld) = withheld else {
                if let Some(earlier) = refused {
                    failure.absorb(earlier);
                }
                failure.done = done;
                return Err(failure);
            };
            match &mut refused {
                Some(earlier) => {
                    earlier.withheld.extend(withheld);
                    earlier.absorb(failure);
                }
                None => {
                    failure.withheld = withheld;
                    refused = Some(failure);
                }
            }
        }
    }
    match refused {
        Some(mut refused) => {
            refused.done = done;
            Err(refused)
        }
        None => Ok(done),
    }
}

fn imap_flag_for_keyword(keyword: &str) -> Flag {
    Flag::from_neutral_keyword(keyword)
}

#[cfg(test)]
mod tests;
