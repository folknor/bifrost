//! Plan flag writes and check for send markers before changing membership.
//!
//! A `$bifrost-` keyword states a fact about the message it is on. bifrost's
//! JMAP doors write them, and one mailbox can be open over both protocols: a
//! message without its hold marker looks like an ordinary draft, and an
//! Outlook user whose scheduled message is then sent as a draft has sent it
//! twice. So no caller names one ([`admit`]), and a `FlagOp::Set`, the only
//! operation that touches flags it does not name, reads each target's flags
//! first. Membership changes and edits adding `\Deleted` share that read
//! ([`blocks_membership`]).
//!
//! For a replacement, the read decides how each target is written:
//!
//! - With a MODSEQ, the replacement stays one STORE that lists the target's
//!   own markers beside the requested flags, guarded by a MODSEQ no newer than
//!   the flags read. A marker added after the read makes the server refuse it.
//! - Without one no guard exists, and a marker added after the read would be
//!   stripped by any replacing STORE. The replacement is sent as the flags to
//!   add and the flags to remove instead, which never touches a marker. It is
//!   not atomic: two clients replacing flags at once can leave a mixture.

use bifrost_types::{
    AccountError, AccountOperation, BatchFailure, BatchSuccess, FlagOp, FlagSet, ItemOutcome,
    MutationSuccess, Protocol, UnsupportedReason,
};

use super::super::{DecodedObjectId, FolderWalk, ImapAccount, PooledConn};
use super::{DecodedSubmission, FlagGroup, MutationOutput, unusable_checkout_error};
use crate::types::flag::StoreFlag;
use crate::types::{
    FetchAttr, FetchResponse, Flag, ModSeq, StoreOperation, UidSetExpr, UidValidity,
};

/// The STOREs one group of targets needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StorePlan {
    Single(StoreOperation, Vec<Flag>),
    /// `+FLAGS`, then `-FLAGS`.
    Patch {
        add: Vec<Flag>,
        remove: Vec<Flag>,
    },
}

impl StorePlan {
    /// A replacement still needs the markers read from each target.
    pub(super) fn requested(op: &FlagOp) -> Option<Self> {
        Some(match op {
            FlagOp::Set(flags) => {
                Self::Single(StoreOperation::ReplaceSilent, wire_flags(&settable(flags)))
            }
            FlagOp::Add(flags) => Self::Single(StoreOperation::AddSilent, wire_flags(flags)),
            FlagOp::Remove(flags) => Self::Single(StoreOperation::RemoveSilent, wire_flags(flags)),
            FlagOp::Patch { add, remove } => {
                return Self::delta(wire_flags(add), wire_flags(remove));
            }
            _ => return None,
        })
    }

    // A later EXPUNGE by any client can remove a message marked
    // \Deleted. Users expect the same schedule protection as for delete.
    fn marks_deleted(&self) -> bool {
        match self {
            Self::Single(StoreOperation::AddSilent | StoreOperation::ReplaceSilent, flags)
            | Self::Patch { add: flags, .. } => flags.contains(&Flag::Deleted),
            Self::Single(..) => false,
        }
    }

    pub(super) fn needs_read(&self) -> bool {
        matches!(self, Self::Single(StoreOperation::ReplaceSilent, _)) || self.marks_deleted()
    }

    /// `None` when there is nothing to add or remove.
    fn delta(add: Vec<Flag>, remove: Vec<Flag>) -> Option<Self> {
        Some(match (add.is_empty(), remove.is_empty()) {
            (true, true) => return None,
            (false, true) => Self::Single(StoreOperation::AddSilent, add),
            (true, false) => Self::Single(StoreOperation::RemoveSilent, remove),
            (false, false) => Self::Patch { add, remove },
        })
    }
}

pub(super) fn wire_flags(flags: &FlagSet) -> Vec<Flag> {
    canonical(
        flags
            .iter()
            .map(|flag| Flag::from_neutral_keyword(flag))
            .collect(),
    )
}

/// One order per set, so two targets with the same flags compare equal.
fn canonical(mut flags: Vec<Flag>) -> Vec<Flag> {
    flags.sort_by_cached_key(|flag| flag.as_imap_str().to_ascii_lowercase());
    flags.dedup();
    flags
}

/// The flags a replacement asks for, without `\Recent`. The server sets that
/// one on new mail and the flag views show it, so a client that reads a new
/// message's flags, changes one and writes the set back names it. An Outlook
/// user expects that edit to work on new mail too. No client can set or clear
/// `\Recent`, so leaving it out gives the state that was asked for.
pub(in crate::account) fn settable(flags: &FlagSet) -> FlagSet {
    flags
        .iter()
        .filter(|name| Flag::from_neutral_keyword(name) != Flag::Recent)
        .cloned()
        .collect()
}

/// Admission and read-back compare requests in the same wire vocabulary.
pub(in crate::account) fn normalized_flags(flags: &FlagSet) -> FlagSet {
    flags
        .iter()
        .map(|flag| Flag::from_neutral_keyword(flag).as_imap_str().to_owned())
        .collect()
}

/// Refuse a caller flag operation no target can be given: an invalid one, or
/// one naming a marker. Both bulk doors run this before any target.
pub(in crate::account) fn admit(op: &FlagOp) -> Result<(), AccountError> {
    // The two sides must be disjoint in the vocabulary STORE uses.
    if let FlagOp::Patch { add, remove } = op {
        FlagOp::Patch {
            add: normalized_flags(add),
            remove: normalized_flags(remove),
        }
        .validate_for_account(Protocol::Imap)?;
    } else {
        op.validate_for_account(Protocol::Imap)?;
    }
    // Validate both halves before the first STORE. An Outlook user who
    // mistypes a category expects the whole edit to fail, without adding
    // the new category or clearing existing flags on a replacement.
    let check = |flags: &FlagSet| {
        flags.iter().try_for_each(|name| {
            admit_flag(
                &Flag::from_neutral_keyword(name),
                AccountOperation::UpdateFlags,
            )
        })
    };
    match op {
        FlagOp::Add(flags) | FlagOp::Remove(flags) => check(flags),
        FlagOp::Set(flags) => check(&settable(flags)),
        FlagOp::Patch { add, remove } => {
            check(add)?;
            check(remove)
        }
        _ => Ok(()),
    }
}

/// The encoder filters server-only observations. A caller naming one
/// explicitly would otherwise get success for a different operation.
pub(in crate::account) fn admit_flag(
    flag: &Flag,
    operation: AccountOperation,
) -> Result<(), AccountError> {
    match StoreFlag::from_observed(flag) {
        Ok(Some(_)) if !flag.is_bifrost_marker() => Ok(()),
        Ok(_) => Err(super::super::error::unsupported_with_reason(
            operation,
            UnsupportedReason::FlagOperation,
        )),
        Err(_) => Err(super::super::error::malformed(
            "invalid IMAP flag keyword",
            operation,
        )),
    }
}

/// Whether an item was refused for its markers alone, before any write to it.
pub(in crate::account) fn is_marker_refusal(error: &AccountError) -> bool {
    error.unsupported_reason() == Some(UnsupportedReason::RequestShape)
        && matches!(
            error.scope(),
            Some(bifrost_types::ErrorScope::Message { .. })
        )
}

fn read_guard(guard: Option<ModSeq>, observed: Option<ModSeq>) -> Option<ModSeq> {
    match (guard, observed) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The guard and flags one target is replaced under, from the flags read.
/// `guard` is the caller's MODSEQ or the cache's, if either is known.
///
/// The guard is never newer than `observed`, even when the caller's is: a
/// value ahead of the message would admit a marker added after the read.
/// `None` for the plan means the flags read already are the requested state.
fn replacement(
    requested: &[Flag],
    observed: &[Flag],
    observed_at: Option<ModSeq>,
    guard: Option<ModSeq>,
) -> (Option<ModSeq>, Option<StorePlan>) {
    if let Some(observed_at) = observed_at {
        let markers = observed.iter().filter(|flag| flag.is_bifrost_marker());
        let flags = canonical(requested.iter().chain(markers).cloned().collect());
        return (
            read_guard(guard, Some(observed_at)),
            Some(StorePlan::Single(StoreOperation::ReplaceSilent, flags)),
        );
    }
    let add = requested
        .iter()
        .filter(|flag| flag.is_writable() && !observed.contains(flag))
        .cloned()
        .collect();
    // An observed flag no STORE can spell (a server's own `\` extension, a
    // malformed keyword) stays on the message: a user marking it read expects
    // that to work, not a refusal over a flag no client could have set.
    let remove = observed
        .iter()
        .filter(|flag| !flag.is_bifrost_marker() && !requested.contains(flag))
        .filter(|flag| matches!(StoreFlag::from_observed(flag), Ok(Some(_))))
        .cloned()
        .collect();
    (None, StorePlan::delta(canonical(add), canonical(remove)))
}

/// One target's flags and the MODSEQ read with them.
type ReadFlags<'a> = (&'a [Flag], Option<ModSeq>);

// Match JMAP membership checks. Deleting a held message cannot cancel
// delivery, moving it can break verification, and claims protect recovery.
// An Outlook user expects to file, delete and copy ordinary Sent mail.
// Links and acceptance can corroborate an earlier send of the source
// draft, but neither enrolls the copy in recovery or locks it as a draft.
// A digest alone, a staging placeholder and unknown keywords are also
// no evidence of a hold or claim. Reserve them against flag edits only.
// COPY must also avoid creating an unusable draft by cloning consumed,
// except as a leg of a conversation move, which files the retired draft.
// Discard rechecks that same draft rule in case another client sent it.
// COPY and MOVE have no UNCHANGEDSINCE, and even a guarded Deleted
// STORE cannot lock the subsequent EXPUNGE.
fn blocks_membership(
    kind: &super::MutationKind,
    operation: AccountOperation,
    flags: &[Flag],
) -> bool {
    use bifrost_types::compose::draft_markers;

    let draft_rule =
        operation == AccountOperation::DraftDiscard || matches!(kind, super::MutationKind::Copy(_));
    flags.iter().any(|flag| {
        let keyword = flag.as_imap_str();
        if draft_rule {
            draft_markers::blocks_draft(keyword)
        } else {
            keyword.eq_ignore_ascii_case(draft_markers::HOLD_KEYWORD)
                || draft_markers::is_operation_marker(keyword)
        }
    })
}

type Prepared = (DecodedObjectId, Option<ModSeq>, Option<ModSeq>);

/// The selection used to check a folder window before a write.
pub(super) struct FlagReadScope<'a> {
    pub(super) account: &'a ImapAccount,
    pub(super) conn: &'a PooledConn,
    pub(super) walk: &'a FolderWalk,
    pub(super) uidvalidity: UidValidity,
    pub(super) has_modseq: bool,
    pub(super) operation: AccountOperation,
}

impl FlagReadScope<'_> {
    /// Read the targets' flags and group them by the STORE each needs, those
    /// without a caller guard first. A target that gets no STORE is answered
    /// here, into `results` or the bulk output.
    ///
    /// The read is preparation: a stop, a close or a failure before the first
    /// STORE leaves every target unsent. A failed read answers its own targets
    /// and never ends the stream, not even one the server refused for lack of
    /// rights: this folder could be selected, so the refusal says nothing about
    /// the next one, whose messages the user also asked to change.
    pub(super) async fn plan(
        &self,
        requested: &StorePlan,
        submissions: Vec<DecodedSubmission>,
        output: &mut MutationOutput<'_>,
        results: &mut Vec<ItemOutcome<MutationSuccess>>,
    ) -> Vec<FlagGroup> {
        let Some((mut submissions, read)) = self.prepare(submissions, output, results).await else {
            return Vec::new();
        };
        let mut answered = Vec::new();
        let mut groups: Vec<FlagGroup> = Vec::new();
        let marks_deleted = requested.marks_deleted();
        submissions.sort_by_key(|(_, caller, _)| caller.is_some());
        for (id, caller, cached) in submissions {
            let row = self.target_flags(&read, &id, caller.is_some());
            let (observed, observed_at) = match row {
                Ok(Some(row)) => row,
                Ok(None) => {
                    // The read proved the message gone, as hydration reads it.
                    answered.push(ItemOutcome::Succeeded(BatchSuccess::new(
                        id.id,
                        MutationSuccess::Skipped,
                    )));
                    continue;
                }
                Err(error) => {
                    answered.push(ItemOutcome::Failed(BatchFailure::new(id.id, error)));
                    continue;
                }
            };
            if marks_deleted
                && blocks_membership(&super::MutationKind::Destroy, self.operation, observed)
            {
                answered.push(self.marker_failure(id.id));
                continue;
            }
            let guard = caller.or(cached);
            let (unchanged_since, plan) = match requested {
                StorePlan::Single(StoreOperation::ReplaceSilent, flags) => {
                    replacement(flags, observed, observed_at, guard)
                }
                _ => (read_guard(guard, observed_at), Some(requested.clone())),
            };
            let Some(plan) = plan else {
                answered.push(ItemOutcome::Succeeded(BatchSuccess::new(
                    id.id,
                    MutationSuccess::Applied,
                )));
                continue;
            };
            let caller_guard = caller.is_some();
            match groups.iter_mut().find(|group| {
                group.unchanged_since == unchanged_since
                    && group.caller_guard == caller_guard
                    && group.plan == plan
            }) {
                Some(group) => group.ids.push(id),
                None => groups.push(FlagGroup {
                    unchanged_since,
                    caller_guard,
                    plan,
                    ids: vec![id],
                }),
            }
        }
        output.wire_outcomes(results, answered, self.conn);
        groups
    }

    fn marker_failure(&self, id: bifrost_types::ObjectId) -> ItemOutcome<MutationSuccess> {
        let error = AccountError::unsupported(self.operation, Protocol::Imap)
            .into_builder()
            .unsupported_reason(UnsupportedReason::RequestShape)
            .text(bifrost_types::DiagnosticText::support_only(
                "message carries a send hold, operation claim or consumed draft marker",
            ))
            .scope(bifrost_types::ErrorScope::Message { id: id.clone() })
            .try_build()
            .expect("message-scoped marker refusal");
        ItemOutcome::Failed(BatchFailure::new(id, error))
    }

    /// Check one window on the checkout that will issue the write. SELECT
    /// FLAGS describes the mailbox, not the keywords of each message.
    pub(super) async fn membership(
        &self,
        submissions: Vec<DecodedSubmission>,
        kind: &super::MutationKind,
        highest: Option<ModSeq>,
        output: &mut MutationOutput<'_>,
        results: &mut Vec<ItemOutcome<MutationSuccess>>,
    ) -> Vec<DecodedSubmission> {
        let Some((submissions, read)) = self.prepare(submissions, output, results).await else {
            return Vec::new();
        };
        let mut admitted = Vec::new();
        let mut answered = Vec::new();
        for (id, caller, cached) in submissions {
            debug_assert!(caller.is_none());
            match self.target_flags(&read, &id, false) {
                Ok(Some((flags, observed))) if !blocks_membership(kind, self.operation, flags) => {
                    // SELECT's high water precedes the read, so even cold
                    // targets with different MODSEQs can share one STORE.
                    // A newer row (e.g. a retained selection) can guard
                    // itself. Never advance a cache guard for this write.
                    let guard = read_guard(cached, highest.max(observed));
                    admitted.push((id, guard));
                }
                Ok(Some(_)) => {
                    answered.push(self.marker_failure(id.id));
                }
                Ok(None) => answered.push(ItemOutcome::Succeeded(BatchSuccess::new(
                    id.id,
                    MutationSuccess::Skipped,
                ))),
                Err(error) => answered.push(ItemOutcome::Failed(BatchFailure::new(id.id, error))),
            }
        }
        output.wire_outcomes(results, answered, self.conn);
        admitted
    }

    async fn prepare(
        &self,
        submissions: Vec<DecodedSubmission>,
        output: &mut MutationOutput<'_>,
        results: &mut Vec<ItemOutcome<MutationSuccess>>,
    ) -> Option<(Vec<Prepared>, super::super::get::RequestedRows)> {
        let ids = |submissions: Vec<DecodedSubmission>| submissions.into_iter().map(|(id, _)| id);
        let uids: Vec<_> = submissions.iter().map(|(id, _)| id.uid).collect();
        let operand = UidSetExpr::from_uids(uids.iter().copied())?;
        if !output.ready().await {
            output.stopped_on(ids(submissions), self.conn);
            return None;
        }
        // Taken before the read: the cache can only advance meanwhile.
        let submissions: Vec<_> = submissions
            .into_iter()
            .map(|(id, caller)| {
                let cached = if caller.is_none()
                    && !matches!(
                        self.operation,
                        AccountOperation::BulkMove | AccountOperation::AddToContainer
                    ) {
                    self.walk.modseq(self.uidvalidity, id.uid.get())
                } else {
                    None
                };
                (id, caller, cached)
            })
            .collect();
        let read = match unusable_checkout_error(self.conn, self.operation, &self.walk.name) {
            Some(error) => Err(error),
            None => {
                let fence = output.fence(self.account);
                let read = self.read_flags(&operand, &uids);
                let read = match &fence {
                    Some(fence) => fence.scope(false, read).await,
                    None => read.await,
                };
                // Also after a read that completed: a target answered below
                // without a STORE never meets the fence of a first leg.
                if fence.is_some_and(|fence| fence.rejected()) || !output.ready().await {
                    output.stopped_on(submissions.into_iter().map(|(id, ..)| id), self.conn);
                    return None;
                }
                read.map_err(|error| self.unsent(error))
            }
        };
        match read {
            Ok(rows) => Some((submissions, rows)),
            Err(error) => {
                let ids = submissions.into_iter().map(|(id, ..)| id).collect();
                output.wire_outcomes(results, super::failed_all(ids, error), self.conn);
                None
            }
        }
    }

    async fn read_flags(
        &self,
        operand: &UidSetExpr,
        uids: &[crate::types::Uid],
    ) -> Result<super::super::get::RequestedRows, crate::Error> {
        let mut attrs = vec![FetchAttr::Uid, FetchAttr::Flags];
        if self.has_modseq {
            attrs.push(FetchAttr::ModSeq);
        }
        let requested: Vec<u32> = uids.iter().map(|uid| uid.get()).collect();
        let fetches = self
            .conn
            .connection()
            .uid_fetch(
                operand.as_sequence_set(),
                &attrs,
                self.account.command_timeout(),
            )
            .await?;
        // The MODSEQs stay out of the cache: it guards writes against what the
        // consumer was last shown, and the consumer does not see these.
        let rows = super::super::get::merge_requested_fetches(fetches, &requested, |_, _| {
            Ok::<(), crate::Error>(())
        })?;
        rows.observe_outside(
            self.account
                .observer(&self.walk.name, self.conn.connection()),
        );
        Ok(rows)
    }

    /// The flags of one target and the MODSEQ read with them; `None` when it
    /// is gone. `merge_requested_fetches` never pairs flags with a MODSEQ
    /// newer than they are.
    fn target_flags<'r>(
        &self,
        read: &'r super::super::get::RequestedRows,
        id: &DecodedObjectId,
        caller_guard: bool,
    ) -> Result<Option<ReadFlags<'r>>, AccountError> {
        let uid = id.uid.get();
        let Some(row) = read.rows.get(&uid) else {
            if read.unattributed {
                return Err(self.unsent(super::super::get::unattributed_answer(uid)));
            }
            return Ok(None);
        };
        let missing = |item: &str| {
            self.unsent(crate::Error::Provider(
                crate::error::ProviderFailure::Missing(format!(
                    "FETCH response lacked {item} for UID {uid}"
                )),
            ))
        };
        let FetchResponse { flags, mod_seq, .. } = row;
        let flags = flags.as_deref().ok_or_else(|| missing("FLAGS"))?;
        let observed_at = mod_seq
            .filter(|_| self.has_modseq)
            .and_then(|modseq| ModSeq::new(modseq.get()));
        if caller_guard && observed_at.is_none() {
            // Only a guarded replacement keeps the caller's guarantee.
            return Err(missing("MODSEQ"));
        }
        Ok(Some((flags, observed_at)))
    }

    /// A failure of the read, which is evidence about the read alone: the
    /// flag write it prepared was never sent.
    fn unsent(&self, error: crate::Error) -> AccountError {
        self.walk.error(
            error.for_unsent_operation(),
            super::super::error::ImapErrorContext::operation(self.operation)
                .with_folder_scope(&self.walk.name),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(names: &[&str]) -> Vec<Flag> {
        canonical(names.iter().map(|name| Flag::from_imap_str(name)).collect())
    }

    #[test]
    fn a_guarded_replacement_lists_the_markers_and_is_never_newer_than_the_read() {
        let observed = flags(&["old", "$Bifrost-Held", "\\Recent"]);
        for (guard, expected) in [(None, 10), (ModSeq::new(7), 7), (ModSeq::new(100), 10)] {
            assert_eq!(
                replacement(&flags(&["\\Seen"]), &observed, ModSeq::new(10), guard),
                (
                    ModSeq::new(expected),
                    Some(StorePlan::Single(
                        StoreOperation::ReplaceSilent,
                        flags(&["$bifrost-held", "\\Seen"])
                    ))
                )
            );
        }
    }

    #[test]
    fn an_unguarded_replacement_is_the_difference_and_names_no_marker() {
        let plan = |requested: &[&str], observed: &[&str]| {
            replacement(&flags(requested), &flags(observed), None, None)
        };
        assert_eq!(
            plan(
                &["\\Seen", "kept"],
                &["KEPT", "old", "$bifrost-held", "\\Recent", "\\Vendor"]
            ),
            (
                None,
                Some(StorePlan::Patch {
                    add: flags(&["\\Seen"]),
                    remove: flags(&["old"]),
                })
            )
        );
        // A literal keyword `$seen` is not `\Seen`, which stays.
        assert_eq!(
            plan(&["\\Seen"], &["\\Seen", "$seen"]).1,
            Some(StorePlan::Single(
                StoreOperation::RemoveSilent,
                flags(&["$seen"])
            ))
        );
        assert_eq!(plan(&[], &["$bifrost-held"]).1, None);
    }

    #[test]
    fn a_patch_cannot_add_and_remove_the_same_wire_flag() {
        for (neutral, system) in [
            ("$SEEN", r"\Seen"),
            ("$Answered", r"\ANSWERED"),
            ("$flagged", r"\Flagged"),
        ] {
            for (a, b) in [(neutral, system), (system, neutral)] {
                let op = FlagOp::Patch {
                    add: FlagSet::from([a.to_owned()]),
                    remove: FlagSet::from([b.to_owned()]),
                };
                assert!(matches!(
                    admit(&op).unwrap_err().kind(),
                    bifrost_types::AccountErrorKind::Request(
                        bifrost_types::RequestErrorKind::Malformed
                    )
                ));
            }
        }
    }

    #[test]
    fn invalid_store_flags_fail_before_any_write() {
        let plain = || FlagSet::from(["$seen".to_owned()]);
        for name in [r"\*", "bad keyword", r"\Vendor"] {
            let invalid = || FlagSet::from([name.to_owned()]);
            for op in [
                FlagOp::Set(invalid()),
                FlagOp::Patch {
                    add: plain(),
                    remove: invalid(),
                },
            ] {
                assert!(admit(&op).is_err(), "{op:?}");
                assert_eq!(
                    crate::account::inventory::imap_flag_target(&plain(), &op),
                    bifrost_types::FlagTargetState::Indeterminate
                );
            }
        }
        assert!(admit(&FlagOp::Set(FlagSet::default())).is_ok());
    }

    #[test]
    fn a_replacement_written_back_from_new_mail_ignores_recent() {
        let read_back = FlagOp::Set(FlagSet::from([r"\recent".to_owned(), r"\seen".to_owned()]));
        assert!(admit(&read_back).is_ok());
        assert_eq!(
            StorePlan::requested(&read_back),
            Some(StorePlan::Single(
                StoreOperation::ReplaceSilent,
                flags(&[r"\Seen"])
            ))
        );
        for op in [FlagOp::Add, FlagOp::Remove] {
            assert!(admit(&op(FlagSet::from([r"\Recent".to_owned()]))).is_err());
        }
    }

    #[test]
    fn every_operation_shape_naming_a_marker_is_refused() {
        let marker = || FlagSet::from(["$BIFROST-held".to_owned()]);
        let plain = || FlagSet::from(["\\Seen".to_owned()]);
        for op in [
            FlagOp::Add(marker()),
            FlagOp::Remove(marker()),
            FlagOp::Set(marker()),
            FlagOp::Patch {
                add: marker(),
                remove: plain(),
            },
            FlagOp::Patch {
                add: plain(),
                remove: marker(),
            },
        ] {
            let error = admit(&op).expect_err("a marker is not the caller's to write");
            assert_eq!(
                error.kind(),
                &bifrost_types::AccountErrorKind::Unsupported(AccountOperation::UpdateFlags)
            );
        }
        assert!(admit(&FlagOp::Set(plain())).is_ok());
    }
}
