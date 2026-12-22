//! Writer operations: reset.

use super::*;

/// Who a backfill lane read starts an attempt for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneReader {
    /// The engine's orchestrator, whose previous walk is over.
    Walk,
    /// A consumer's own attempt, which may run beside the engine's.
    Permit,
}

impl Writer {
    pub(super) async fn get_backfill(
        &mut self,
        scope: CursorScope,
        done: oneshot::Sender<Result<BackfillLaneRead, Error>>,
    ) {
        let _ = done.send(self.read_backfill(&scope, LaneReader::Walk).await);
    }

    /// Take `scope`'s standing backfill loss, if one stands: retire and fence
    /// the publications minted before now, keep their debt, and, unless every
    /// stored row stops before the first lost page, condemn the rows. Answers
    /// whether it condemned them; the caller settles the mark it owes then.
    ///
    /// The mark takes the loss's place in this writer's ledger before any
    /// await, so nothing afterwards depends on the store having answered. A
    /// loss recorded from here on is a new one.
    async fn take_backfill_loss(&mut self, scope: &CursorScope) -> bool {
        let Some(taken) = self.coverage.take_backfill_loss(scope) else {
            return false;
        };
        // The retirement can be what a pause was waiting for.
        self.control.publish_boundary_progress();
        let store = Arc::clone(&self.store);
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        let now = jiff::Timestamp::now().as_second();
        for stamped in &taken.debt.reports {
            store.accrue(ledger).ingest_debt_only(stamped, now);
        }
        if !taken.sound {
            // Whatever a consumer attempt read is condemned with the rows,
            // even if the delete then fails.
            self.backfill_permits.revoke_scope(scope);
            store.forget_backfill_durable(scope);
            store.accrue(ledger).owe_purge(scope, PurgeLane::Backfill);
            return true;
        }
        if !taken.debt.reports.is_empty()
            && let Err(error) = persist_ledger_only(&self.account_id, &store, ledger).await
        {
            tracing::warn!(
                target: "bifrost.sync.backfill",
                account = ?self.account_id,
                scope = ?scope,
                error = %error,
                "could not persist the debt of backfill pages retired after a loss"
            );
        }
        false
    }

    /// Settle `scope`'s standing backfill loss, deleting the rows it
    /// condemned. A no-op when none stands: a lane read or a reset may have
    /// taken it since the request was sent. A refused delete is answered, and
    /// leaves the purge mark, under which no lane read hands the rows out.
    pub(super) async fn settle_backfill_loss(&mut self, scope: &CursorScope) -> Result<(), Error> {
        if !self.take_backfill_loss(scope).await {
            return Ok(());
        }
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        settle_purge(
            &self.account_id,
            &self.store,
            ledger,
            &mut self.completed_backfills,
            &mut self.provisional.rows,
            scope,
            PurgeLane::Backfill,
        )
        .await
    }

    /// Read the lane for an attempt that is about to start.
    ///
    /// A standing loss is settled first, so no attempt begins over one. That
    /// is safe while an engine walk is running: a loss that stands during a
    /// walk was recorded after the walk's baseline, so the walk is poisoned
    /// and runs again whatever is retired here.
    ///
    /// Then an owed purge. A store that refuses the delete does not fail the
    /// read, for any producer of the mark: an enterprise user expects the mail
    /// delivered, not held for bookkeeping. The attempt starts over with no
    /// position under the lane's current generation and becomes a replay
    /// ([`BackfillPermits::replays`]). What was minted before that is fenced
    /// first, so an acknowledgement that still passes is the replay's own. A
    /// permit joining a replay does not try the delete again, which would move
    /// the generation the replay publishes under; a walk does, because the
    /// orchestrator runs one walk at a time and its last one is over.
    async fn read_backfill(
        &mut self,
        scope: &CursorScope,
        reader: LaneReader,
    ) -> Result<BackfillLaneRead, Error> {
        let control = self.control.clone();
        let retirements = control.lane_retirements();
        let admission = retirements.admit(scope, &[PurgeLane::Backfill])?;
        // Sampled no later than the take: a loss after it moves the watermark
        // away from this reading.
        let baseline = self.coverage.undelivered_watermark(scope);
        self.take_backfill_loss(scope).await;
        let account_id = self.account_id.clone();
        let store = Arc::clone(&self.store);
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        let replaying = self.backfill_permits.replaying(scope);
        if (reader == LaneReader::Walk || !replaying)
            && let Err(error) = settle_purge(
                &account_id,
                &store,
                ledger,
                &mut self.completed_backfills,
                &mut self.provisional.rows,
                scope,
                PurgeLane::Backfill,
            )
            .await
        {
            if store.displaced()
                || matches!(error, Error::LaneRetirementPending)
                || ledger.owed_retirement(scope, PurgeLane::Backfill).is_some()
            {
                return Err(error);
            }
            tracing::warn!(
                target: "bifrost.sync.backfill",
                account = ?account_id,
                scope = ?scope,
                error = %error,
                "could not drop condemned backfill rows; the scope is walked from its \
                 beginning and its progress resumes only once that walk completes"
            );
            if !replaying {
                let debt = self.coverage.invalidate_scope_backfill(scope);
                control.publish_boundary_progress();
                let now = jiff::Timestamp::now().as_second();
                for stamped in &debt.reports {
                    store.accrue(ledger).ingest_debt_only(stamped, now);
                }
                self.coverage.backfill_rewound(scope);
                self.backfill_permits.revoke_scope(scope);
                self.backfill_permits.replays.insert(scope.clone());
            }
        }
        let condemned = ledger.purge_owed(scope, PurgeLane::Backfill);
        if !condemned {
            self.backfill_permits.replays.remove(scope);
        }
        // After every fence this turn raised.
        let authority = crate::cursor::coverage::BackfillAuthority {
            baseline,
            floor: self.coverage.backfill_floor(),
        };

        let selected = if condemned {
            // Condemned rows are no position, so they need not decode either.
            store
                .read_backfill_generation(&account_id, scope)
                .await
                .map(|generation| crate::LaneRead {
                    generation,
                    checkpoint: None,
                })
        } else {
            store.read_backfill_lane(&account_id, scope).await
        };
        let lane = selected.and_then(|selected| {
            let _admitted = retirements.validate(scope, &admission)?;
            if condemned {
                self.completed_backfills.remove(scope);
                return Ok(selected);
            }
            validate_backfill_selection(
                scope,
                self.completed_backfills.get(scope) == Some(&selected.generation),
                selected.checkpoint.as_ref(),
            )?;
            if selected
                .checkpoint
                .as_ref()
                .is_some_and(proves_backfill_completion)
            {
                self.completed_backfills
                    .insert(scope.clone(), selected.generation);
            }
            Ok(selected)
        })?;
        Ok(BackfillLaneRead { lane, authority })
    }

    /// Issue the permit in the same writer turn as the read. The backend
    /// returns the position and its generation in one snapshot.
    ///
    /// The read settles a standing loss, so the position never stands past a
    /// lost page and the permit does not depend on the orchestrator having run:
    /// a standalone writer has none, and one parked at an operator block or
    /// waiting for a stream subscriber walks nothing. A loss recorded after the
    /// read's baseline moves the watermark, so the issue is refused
    /// (`Superseded`, retry) and a persist under the permit is too.
    ///
    /// Not covered: a loss recorded while a persist's store write is in flight.
    /// The row counts as unordered, so settling that loss condemns it.
    pub(super) async fn issue_backfill_permit(
        &mut self,
        scope: CursorScope,
        done: oneshot::Sender<Result<(BackfillPermit, Option<BackfillCheckpoint>), Error>>,
    ) {
        let control = self.control.clone();
        let retirements = control.lane_retirements();
        let admission = match retirements.admit(&scope, &[PurgeLane::Backfill]) {
            Ok(admission) => admission,
            Err(error) => {
                let _ = done.send(Err(error));
                return;
            }
        };
        let result = match self.read_backfill(&scope, LaneReader::Permit).await {
            Ok(read) if self.coverage.undelivered_watermark(&scope) != read.authority.baseline => {
                Err(Error::Superseded)
            }
            read => read.and_then(|BackfillLaneRead { lane, authority }| {
                let _admitted = retirements.validate(&scope, &admission)?;
                let permit = self.backfill_permits.issue(
                    self.account_id.clone(),
                    scope.clone(),
                    authority,
                    lane.generation,
                );
                Ok((permit, lane.checkpoint))
            }),
        };
        let _ = done.send(result);
    }

    /// A consumer's own backfill progress. Carries no publication, so it is
    /// judged by the permit (freshness, and the loss watermark its resume
    /// position was validated against) and by the ledger (completion), the
    /// checks an acknowledgement gets from its claim and from
    /// `completion_refusal`. The watermark here guards the rows the attempt
    /// read, not pages it published: the engine published none of them.
    pub(super) async fn persist_backfill(
        &mut self,
        permit: BackfillPermit,
        checkpoint: BackfillCheckpoint,
        done: oneshot::Sender<Result<crate::AckOutcome, Error>>,
    ) {
        if checkpoint.scope != permit.scope {
            let _ = done.send(Err(Error::Other(format!(
                "backfill checkpoint for {:?} offered on a permit for {:?}",
                checkpoint.scope, permit.scope
            ))));
            return;
        }
        // Rows this attempt read were deleted after it started: a provider
        // deletion, a settled page loss or an account reset. Writing now would
        // put a resume position past ground the replacement walk must re-read.
        // And a loss recorded against the scope since the permit's resume
        // position was validated condemns the rows that position extends,
        // before anything has settled it.
        if !self.backfill_permits.is_current(&permit)
            || self.coverage.undelivered_watermark(&permit.scope) != permit.authority.baseline
        {
            let _ = done.send(Err(Error::Superseded));
            return;
        }
        let retirements = self.control.lane_retirements();
        let admission = match retirements.admit(&checkpoint.scope, &[PurgeLane::Backfill]) {
            Ok(admission) => admission,
            Err(error) => {
                let _ = done.send(Err(error));
                return;
            }
        };
        let account_id = self.account_id.clone();
        let store = Arc::clone(&self.store);
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        // A current permit was issued after any condemnation, and issuing it
        // read the rows, which settled the purge or found the store refusing it
        // and started a replay. A replay writes under the mark. Otherwise the
        // same rule is applied once more rather than an argument about who
        // could have reached here.
        if !self.backfill_permits.replaying(&checkpoint.scope)
            && let Err(error) = settle_purge(
                &account_id,
                &store,
                ledger,
                &mut self.completed_backfills,
                &mut self.provisional.rows,
                &checkpoint.scope,
                PurgeLane::Backfill,
            )
            .await
        {
            let _ = done.send(Err(error));
            return;
        }

        let complete_scope =
            proves_backfill_completion(&checkpoint).then(|| checkpoint.scope.clone());
        // A completion marker over open debt makes the next attach skip a scope
        // that still owes objects. The ledger keeps the debt either way, but the
        // marker is what suppresses the walk that would re-read it.
        if crate::backfill::marker::BackfillKey::decode(&checkpoint.partition).is_completion()
            && !ledger.completion_permitted(&checkpoint.scope)
        {
            let _ = done.send(Ok(crate::AckOutcome::Withheld(CompletionRefusal::OpenDebt)));
            return;
        }
        let scope = checkpoint.scope.clone();
        let mut staged = ledger.stage();
        if complete_scope.is_some() {
            // The completion replaces every row the mark condemned, in the
            // same write.
            staged.settle_purge(&scope, PurgeLane::Backfill);
        }
        let result = store
            .apply_transition(
                &account_id,
                CheckpointTransition {
                    row_tag: None,
                    expected_generation: Some(permit.generation),
                    checkpoint: Checkpoint::Backfill(checkpoint),
                    ledger: (*staged).clone(),
                },
            )
            .await;
        if result.is_ok() {
            staged.commit(ledger);
            if complete_scope.is_some() {
                self.backfill_permits.replays.remove(&scope);
            }
        }
        if result.is_ok()
            && let Ok(_admitted) = retirements.validate(&scope, &admission)
        {
            // The write replaced or compacted snapshot rows; the store door
            // dropped them before its await, and this write, carrying no
            // publication, is never announced.
            if let Some(scope) = complete_scope {
                self.completed_backfills.insert(scope, permit.generation);
            }
        }
        let _ = done.send(result.map(|()| crate::AckOutcome::Durable));
    }
    pub(super) async fn reset_account_for_schema_recovery(
        &mut self,
        done: oneshot::Sender<Result<(), Error>>,
    ) {
        let account_id = self.account_id.clone();
        let store = Arc::clone(&self.store);
        let coverage = Arc::clone(&self.coverage);
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        self.backfill_permits.revoke_account();
        // The clear deletes every row the snapshot names, or may have: out of
        // it before the first invalidation can release a pause waiter.
        self.control.forget_all_durable();

        // The account-wide form of the `ResetScope` arm below, with the
        // same two-pass shape. Pass 1 retires every scoped publication,
        // takes the whole carry-forward slot and raises the account
        // fence BEFORE the first await, so nothing registered so far
        // can be acknowledged after the clear. Its debt rides the
        // clear's own atomic ledger write rather than a separate one.
        // The standing losses are taken in the same cut as the raise (see
        // `invalidate_account_taking_losses`): exactly the ones it outdated.
        let (debt, outdated) = coverage.invalidate_account_taking_losses();
        let now = jiff::Timestamp::now().as_second();
        for stamped in &debt.reports {
            store.accrue(ledger).ingest_debt_only(stamped, now);
        }
        // If the clear fails, the rows past each lost page survive it, so the
        // replay obligation moves onto the live ledger as a backfill purge mark
        // before the stage below: a committed clear forgets the marks with the
        // rows, a failed one keeps them, and the failure-path write makes them
        // durable.
        for scope in outdated {
            store.accrue(ledger).owe_purge(&scope, PurgeLane::Backfill);
        }
        // What the clear deletes, the ledger written with it stops naming:
        // barrier resume positions and owed backfill purges. Staged, so a
        // failed clear - which deleted nothing - keeps both. Incidents and
        // their operator decisions survive, as debt does (see
        // `DebtLedger::forget_cleared_rows`).
        let mut staged = ledger.stage();
        staged.forget_cleared_rows();
        staged.rebaseline_after_account_clear(crate::RebaselineReason::SchemaReset);
        let cleared = store
            .clear_account_checkpoints(&account_id, (*staged).clone())
            .await;
        if cleared.is_ok() {
            staged.commit(ledger);
            // The new account demand reaches every live receiver as a
            // destructive marker of the current discovery.
            if let Some(delivery) = coverage.bound_delivery() {
                delivery.set_topology_demand(
                    ledger
                        .rebaseline_demands()
                        .iter()
                        .find(|demand| demand.target == crate::RebaselineTarget::Account)
                        .map(|demand| demand.id),
                );
            }
        }
        // The clear deletes every lineage, or may have: nothing the writer
        // remembers about one is authoritative now. Both copies are dropped,
        // so nothing announces until its scope's lineage is read again.
        self.lineages.clear();
        coverage.forget_lineages();
        // A confirmed clear removed the provisional rows. After an error
        // reconciliation preserves any birth rows that survived the call.
        if cleared.is_ok() {
            self.completed_backfills.clear();
            self.provisional.rows.clear();
        }
        // Pass 2 closes the window the clear's await opened: anything
        // registered meanwhile is retired, fenced and its debt carried.
        let (debt, outdated) = coverage.invalidate_account_taking_losses();
        // Reconcile before adding new loss marks so an earlier clear cannot
        // release a mark owed for a publication that raced with it.
        let reconciled = self.reconcile_checkpoint_write().await;
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        let carried = !debt.reports.is_empty();
        let now = jiff::Timestamp::now().as_second();
        for stamped in &debt.reports {
            store.accrue(ledger).ingest_debt_only(stamped, now);
        }
        // Losses recorded during the clear's await, taken with pass 2's raise.
        // After a committed clear their rows are gone and nothing could have
        // recreated them inside this writer turn; after a failed one they owe a
        // purge, which the failure-path write below persists. One recorded
        // after pass 2's raise - during the reconcile await above, say - was
        // not taken: it is about a walk this clear did not outdate, and stands
        // for its own settlement.
        for scope in outdated {
            if cleared.is_err() {
                store.accrue(ledger).owe_purge(&scope, PurgeLane::Backfill);
            }
        }
        // Written after a FAILED clear too: pass 1 already removed its
        // debt from the coverage ledger, so without this write it would
        // live only in writer memory and be lost if the reset exhausts
        // and the slot detaches. That write cannot change the answer
        // (`cleared` is already `Err`); a pass-2 failure after a
        // committed clear does, so the caller retries.
        let second = if cleared.is_err() || carried {
            match reconciled {
                Ok(()) => persist_ledger_only(&account_id, &store, ledger).await,
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        if let Err(error) = &second {
            tracing::warn!(
                target: "bifrost.sync.changes",
                account = ?account_id,
                error = %error,
                "account reset could not persist the debt of the publications it retired"
            );
        }
        let _ = done.send(cleared.and(second));
    }
    pub(super) async fn reset_scope(
        &mut self,
        scope: CursorScope,
        kind: ScopeReset,
        done: oneshot::Sender<Result<(), Error>>,
    ) {
        let delete_backfill = kind == ScopeReset::Deletion;
        let account_id = self.account_id.clone();
        let store = Arc::clone(&self.store);
        let coverage = Arc::clone(&self.coverage);
        let ledger = self.ledger.as_mut().expect("ledger loaded before dispatch");
        let provisional = &mut self.provisional.rows;
        // Before the first await: the ledger write below can fail before the
        // delete is attempted, and the attempt must be revoked regardless.
        // The purge of both lanes is owed from here on, and the marks ride the
        // first ledger write below with the retired debt. A store that then
        // refuses a delete leaves that lane's mark durable, so this attachment
        // and every later one settle it before reading or writing that lane of
        // the scope: a folder recreated under the same id must neither read
        // back its predecessor's completion marker and skip its cold-start
        // walk, nor resume from its predecessor's change cursor and skip its
        // baseline.
        if delete_backfill {
            self.backfill_permits.revoke_scope(&scope);
            store.accrue(ledger).owe_deletion_purge(&scope);
        }
        // A restart condemns the change row. The mark is owed before the first
        // await too, and it stays in this writer's ledger whatever the store
        // answers: a refused first write leaves it for the next ledger write of
        // this attachment to make durable, and every change read meanwhile
        // settles it first. Once durable, a refused delete no longer depends
        // on the slot's in-memory record: the next attachment's first read of
        // the lane purges the row instead of resuming it. A disable owes
        // nothing (see `ScopeReset::Disable`).
        if kind == ScopeReset::Restart {
            let mut accrual = store.accrue(ledger);
            accrual.owe_purge(&scope, PurgeLane::Change);
            accrual.put_rebaseline_demand(crate::RebaselineDemand::new(
                crate::RebaselineTarget::Scope(scope.clone()),
                crate::RebaselineReason::RestartScope,
            ));
        }
        // A restart or deletion owes the scope's change-lane mark on its own
        // account, so a provisional row there is no longer born-only: flagged
        // refused, no commit can pardon the reset's mark and every read
        // purges the row first. A disable owes no mark and leaves the row's
        // birth mark to its verdict.
        if kind != ScopeReset::Disable
            && let Some(row) = provisional.get_mut(&scope)
        {
            row.refused = true;
            row.reset_condemned = true;
        }
        let mut cursor_gone = false;
        // Every kind deletes the change row, and a deletion the backfill rows:
        // out of the pause snapshot before the first invalidation can release
        // a waiter.
        self.control
            .forget_lanes_durable(&scope, true, delete_backfill);

        // Nothing here touches backfill capacity explicitly, and that is
        // the fix rather than an omission. `invalidate_scope` removes the
        // scope's boundary registrations, and those registrations ARE the
        // capacity, so both passes free it atomically with the retirement
        // - including a page the still-running walk published inside the
        // store awaits below, and including pages a later publication had
        // already superseded. The previous shape kept a separate permit
        // map and needed a reset counter, a per-pass id list, and a rule
        // about registrations racing retirements; each of those was a
        // seam, and each seam was a defect.
        // Retiring the scope's publications and extracting their debt
        // is ONE ledger operation, and it happens BEFORE the first
        // await. Snapshotting the debt first and invalidating after the
        // store writes left an await window in which a still-running
        // scope could register a further publication: invalidation
        // would then retire it, but its debt was never in the
        // persisted snapshot, so the obligation vanished.
        let mut debt = if delete_backfill {
            coverage.invalidate_scope_deleting(&scope)
        } else {
            coverage.invalidate_scope(&scope)
        };
        let now = jiff::Timestamp::now().as_second();
        for stamped in &debt.reports {
            store.accrue(ledger).ingest_debt_only(stamped, now);
        }
        if !delete_backfill {
            carry_backfill_loss(
                &coverage,
                &store,
                ledger,
                &self.control,
                &mut self.backfill_permits,
                &scope,
            );
        }
        let result = async {
            if !delete_backfill {
                // A restart or disable: the retired debt (and a restart's
                // mark) is durable before the delete, and a refused ledger
                // write leaves the row for the retry.
                persist_ledger_only(&account_id, &store, ledger).await?;
                let deleted = store
                    .retire_current(&account_id, &scope, PurgeLane::Change)
                    .await;
                cursor_gone = deleted.is_ok();
                deleted?;
                if kind != ScopeReset::Restart && !ledger.restart_intents.contains(&scope) {
                    return Ok(());
                }
                // The row is gone; release the mark durably. A refused
                // release answers `Err` even though the row is gone: the lane
                // is not usable until the mark is released (its next read
                // would fail on the same write), and the restart's retry owner
                // must stay armed until it is.
                let mut settled = ledger.stage();
                settled.settle_deleted_row(&scope, PurgeLane::Change);
                let released = persist_ledger_only(&account_id, &store, &settled).await;
                if released.is_ok() {
                    settled.commit(ledger);
                }
                return released;
            }
            // A deletion. The marks (and the retired debt) are written before
            // any delete, but a refused write does not stop the deletes: the
            // marks are then held only in this writer's memory, and if every
            // later write (the writer's drain flush included) is refused too
            // they are lost with the attachment, so a row actually deleted now
            // is the surest thing that survives a detach. Both deletes are attempted whatever
            // the others answer, for the same reason.
            // Its answer is not needed: the write after the deletes carries
            // everything it would have, and is the one whose failure counts.
            if persist_ledger_only(&account_id, &store, ledger)
                .await
                .is_err()
            {
                let _ = store.reconcile_ledger(&account_id, ledger).await;
            }
            let backfill = store
                .retire_current(&account_id, &scope, PurgeLane::Backfill)
                .await;
            if backfill.is_ok() {
                self.completed_backfills.remove(&scope);
            }
            let cursor = store
                .retire_current(&account_id, &scope, PurgeLane::Change)
                .await;
            cursor_gone = cursor.is_ok();
            // One more ledger write, whatever happened above: it releases the
            // lanes whose rows are confirmed gone and keeps the others owed. It
            // is also the second attempt at a mark the first write could not
            // make durable, rather than leaving that to whatever ledger write
            // this attachment happens to make before it detaches. A lane is
            // released only durably; a failure here leaves its mark, whose
            // settle then finds nothing to delete.
            let mut settled = ledger.stage();
            if backfill.is_ok() {
                settled.settle_purge(&scope, PurgeLane::Backfill);
            }
            if cursor.is_ok() {
                settled.settle_deleted_row(&scope, PurgeLane::Change);
            }
            let recorded = persist_ledger_only(&account_id, &store, &settled).await;
            if recorded.is_ok() {
                settled.commit(ledger);
            }
            recorded.and(backfill).and(cursor)
        }
        .await;
        // Ownership follows the change row, not the reset request. A
        // refused delete leaves that row abort-owned; release the mark only
        // once its deletion has succeeded, whatever else failed around it.
        // Retaining it cannot let the old attempt's abort delete a
        // freshly established cursor: both reset callers
        // (`establish_if_absent`, `restart_scope_admitted`) re-establish
        // through `run_establish`, which reads the row first and reaches
        // `PersistEstablished` only when the read answered ABSENT. A
        // still-provisional row is answered absent to that live read, so
        // it is overwritten rather than resumed, and the persist then
        // releases the mark. A committed row that survived a failed
        // restart is never resumed: its purge mark makes that read
        // delete it first.
        if cursor_gone {
            provisional.remove(&scope);
        }
        // Second pass, closing the window the deletes just opened.
        // Anything the still-draining scope published while they were
        // in flight is retired here, its debt carried, and the fence
        // moved past it - so a late acknowledgement cannot re-create
        // the cursor row this reset deleted. Ids minted after this
        // point (the re-establish) sit above the fence.
        debt = if delete_backfill {
            coverage.invalidate_scope_deleting(&scope)
        } else {
            coverage.invalidate_scope(&scope)
        };
        let owes_loss = !delete_backfill
            && carry_backfill_loss(
                &coverage,
                &store,
                ledger,
                &self.control,
                &mut self.backfill_permits,
                &scope,
            );
        let mut result = result;
        if !debt.reports.is_empty() || owes_loss {
            let now = jiff::Timestamp::now().as_second();
            for stamped in &debt.reports {
                store.accrue(ledger).ingest_debt_only(stamped, now);
            }
            if let Err(error) = persist_ledger_only(&account_id, &store, ledger).await {
                tracing::warn!(
                    target: "bifrost.sync.changes",
                    account = ?account_id,
                    scope = ?scope,
                    error = %error,
                    "scope reset could not persist debt published during its deletes"
                );
                // A replay obligation taken in this pass lives only in this
                // writer's ledger until some later write lands: the reset
                // must not answer success over it. Quarantine and vanished-
                // scope cleanup log and move on, so for a disable the mark
                // then rides this attachment's next ledger write, a purge
                // settle, or the drain flush.
                if owes_loss {
                    result = result.and(Err(error));
                }
            }
        }
        let _ = done.send(result);
    }
}

/// Move a recorded backfill loss across a row-preserving scope reset, called
/// right after each of the reset's invalidation passes. Answers whether a purge
/// is owed for it.
///
/// A restart or disable keeps the scope's backfill rows (re-walking a
/// completed scope on every cursor invalidation would re-hydrate it for
/// nothing). A loss that stands is known only in memory and only until this
/// attachment ends, so an exit before the writer settles it would hand the next
/// attachment rows that point past the lost page, or a completion marker a
/// `Fixed` plan skips on. A user whose folder restarted after a page was lost
/// expects the missing mail replayed, so a loss taken here becomes a durable
/// backfill purge mark, unless every stored row stops before the lost page:
/// then the restarted scope continues from it. A consumer permit that read the
/// rows is revoked either way.
///
/// Taken after the pass's fence raise, never before it: a loss recorded
/// before the raise is standing, so none falls between a check and the raise.
/// One recorded after the raise is taken too, on the same terms.
pub(super) fn carry_backfill_loss(
    coverage: &PendingCoverage,
    store: &super::FencedStore,
    ledger: &mut crate::cursor::DebtLedger,
    control: &crate::control::SyncControl,
    permits: &mut super::BackfillPermits,
    scope: &CursorScope,
) -> bool {
    if !take_reset_backfill_loss(coverage, control, permits, scope) {
        return false;
    }
    store.accrue(ledger).owe_purge(scope, PurgeLane::Backfill);
    true
}

pub(super) fn take_reset_backfill_loss(
    coverage: &PendingCoverage,
    control: &crate::control::SyncControl,
    permits: &mut super::BackfillPermits,
    scope: &CursorScope,
) -> bool {
    let Some(sound) = coverage.take_backfill_loss_after_reset(scope) else {
        return false;
    };
    control.forget_lanes_durable(scope, false, true);
    permits.revoke_scope(scope);
    !sound
}

/// Complete an owed purge of one lane of `scope` - a provider deletion's
/// (either lane) or a restart's (the change lane) - if it is still owed; a
/// no-op otherwise.
///
/// Every writer path that reads or writes a lane's rows calls this for that
/// lane first. The backfill lane: the backfill read and permit issue, consumer
/// backfill `persist`, and a backfill acknowledgement. The change lane: the
/// change-cursor read, `PersistEstablished`, `ReattachInsert` and a change
/// acknowledgement. So while a lane's mark stands nothing reads the deleted
/// folder's row of that lane. The lanes are settled apart so that one lane's
/// refused delete cannot make the other lane unreadable: the change read gates
/// attach.
///
/// The backfill lane has one exception: once a read has met a store that
/// refuses the delete, the attempt it started is a replay
/// ([`BackfillPermits::replays`]) and writes under the mark without calling
/// this. Its rows are handed to nobody while the mark stands, and a later
/// settle may delete them, which repeats a walk and skips nothing. Its
/// completion replaces every condemned row and releases the mark in one write.
///
/// An op-ordered mark joins or starts an invalidation and refuses transiently
/// until confirmation. The writer can settle the mark on a wake or retry,
/// independently of a reader.
///
/// For a legacy bare purge, the ledger with the mark (and any retired debt) is made durable,
/// the lane's rows are deleted, and only then is a ledger without the lane's
/// mark written and committed. A refused first write leaves the change row for
/// the retry, but not the backfill rows: those are deleted all the same. A failure anywhere leaves the mark, and the
/// caller fails its request with the store error: a resume read answers an
/// error (the orchestrator then walks or establishes from scratch), an
/// acknowledgement fails as a store failure. A confirmed delete releases the
/// in-memory state that names the row at once - a cached completion, or the
/// change row's provisional ownership, which has no row left to roll back.
pub(super) async fn settle_purge(
    account_id: &AccountId,
    store: &Arc<super::FencedStore>,
    ledger: &mut crate::cursor::DebtLedger,
    completed_backfills: &mut HashMap<CursorScope, crate::LaneGeneration>,
    provisional: &mut ProvisionalMap,
    scope: &CursorScope,
    lane: PurgeLane,
) -> Result<(), Error> {
    if let Some(op) = ledger.owed_retirement(scope, lane) {
        let registry = store.retirements.get().expect("writer retirement owner");
        if !registry.confirmed_pair(op, scope, lane) {
            registry.attempt(
                store,
                account_id,
                op,
                &crate::cursor::retirements::Retirement::single(scope, lane),
            );
            return Err(Error::LaneRetirementPending);
        }
        match lane {
            PurgeLane::Backfill => {
                completed_backfills.remove(scope);
                store.backfill_rows_gone(scope);
            }
            PurgeLane::Change => {
                provisional.remove(scope);
            }
        }
        let mut settled = ledger.stage();
        settled.settle_retirement(scope, lane, op);
        settled.settle_deleted_row(scope, lane);
        persist_ledger_only(account_id, store, &settled).await?;
        settled.commit(ledger);
    }
    if !ledger.purge_owed(scope, lane) {
        return Ok(());
    }
    // A provisional row's birth mark waits for its reattach verdict (see
    // `ProvisionalRows`): purging here would delete a row a cutover may still
    // install and that a same-lifecycle claim may adopt. The mark stays owed;
    // a writer of the row releases it in its own atomic write.
    if lane == PurgeLane::Change && super::provisional::born_only(provisional, scope) {
        return Ok(());
    }
    if let Err(error) = persist_ledger_only(account_id, store, ledger).await {
        if lane == PurgeLane::Change || store.displaced() {
            return Err(error);
        }
        // The backfill mark is then only in this writer's memory. If every later
        // write is refused too it is gone with the attachment, and the next one
        // would resume from the condemned rows, so deleting them now is the
        // surest thing that survives (as a scope deletion does).
        let _ = store.reconcile_ledger(account_id, ledger).await;
    }
    match lane {
        PurgeLane::Backfill => {
            store
                .retire_current(account_id, scope, PurgeLane::Backfill)
                .await?;
            completed_backfills.remove(scope);
        }
        PurgeLane::Change => {
            store
                .retire_current(account_id, scope, PurgeLane::Change)
                .await?;
            provisional.remove(scope);
        }
    }
    let mut settled = ledger.stage();
    settled.settle_deleted_row(scope, lane);
    persist_ledger_only(account_id, store, &settled).await?;
    settled.commit(ledger);
    Ok(())
}
