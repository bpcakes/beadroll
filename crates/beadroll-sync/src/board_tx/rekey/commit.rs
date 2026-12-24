use beadroll_core::board::{
    BoardRekeyPlan, QuarantinedLine, RekeyedEvent, ReplicaSegmentDiff, SegmentData,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, Fired, RekeyStageSpec,
    recover_rekey_locked, stage_rekey_locked,
};

use super::BoardRekeyCompletion;
use super::prep::{FetchedForRekey, group_quarantined_files};
use crate::board_sync::ack::prune_contradicted_published_state;
use crate::board_sync::merge::{BoardMergeAcc, BoardMergeScope, merge_board_segments};
use crate::board_sync::transport::Transport;
use crate::error::Error;
use crate::link::SyncDirection;
use crate::tx::Deferred;

pub(super) struct PlannedRekey {
    pub(super) old_replica: ReplicaId,
    pub(super) plan: BoardRekeyPlan,
    pub(super) old_diff: ReplicaSegmentDiff,
    pub(super) install_old: Vec<SegmentData>,
    pub(super) warnings: Vec<String>,
}

pub(super) struct CommittedRekey {
    pub(super) old_replica: ReplicaId,
    pub(super) new_replica: ReplicaId,
    pub(super) binding: BoardBinding,
    pub(super) reemitted: Vec<RekeyedEvent>,
    pub(super) checkpoints: Vec<EventId>,
    pub(super) quarantined: Vec<QuarantinedLine>,
    pub(super) completion: BoardRekeyCompletion,
}

pub(super) struct CommitInputs<'a> {
    pub(super) by: &'a dyn Transport,
    pub(super) store: &'a BoardStore,
    pub(super) fetched: &'a FetchedForRekey,
    pub(super) planned: PlannedRekey,
}

pub(super) fn merge_foreign_before_commit(
    by: &dyn Transport,
    fetched: &FetchedForRekey,
    old_replica: ReplicaId,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    merge_acc: &mut BoardMergeAcc,
) -> Result<(), Error> {
    let store_dir = transport_lock.store().dir();
    prune_contradicted_published_state(store_dir, ws_lock, ws_lock.binding(), &fetched.listing)?;
    let mut remote = by.open(transport_lock, SyncDirection::PullOnly)?;
    let _ = merge_board_segments(
        &mut *remote,
        ws_lock.workspace(),
        &fetched.tip,
        ws_lock.binding(),
        &fetched.listing,
        BoardMergeScope::ForeignOnly(old_replica),
        merge_acc,
    )?;
    Ok(())
}

pub(super) fn commit_and_finish_rekey(
    inputs: CommitInputs<'_>,
    transport_lock: &mut BoardTransportLock<'_>,
    ws_lock: &mut BoardWsLock<'_>,
    deferred: &Deferred,
    merge_acc: &mut BoardMergeAcc,
    warnings: &mut Vec<String>,
) -> Result<CommittedRekey, Error> {
    let CommitInputs {
        by,
        store,
        fetched,
        planned,
    } = inputs;
    let PlannedRekey {
        old_replica,
        plan,
        old_diff,
        install_old,
        warnings: plan_warnings,
    } = planned;
    warnings.extend(plan_warnings);

    // Defer every large staging/plan collection across all early `?` returns under ws.lock.
    let old_diff = deferred.hold_slot(old_diff);
    let install_old = deferred.hold_any(install_old);
    let reemitted_lines = deferred.hold_any(plan.reemitted_lines);
    let reemitted = deferred.hold_any(plan.reemitted);
    let checkpoints = deferred.hold_any(plan.checkpoints);
    let quarantine_files = deferred.hold_any(group_quarantined_files(&plan.quarantined));
    let quarantined = deferred.hold_any(plan.quarantined);

    let new_replica = plan.new_replica;
    let archive_stamp = ws_lock.workspace().settings.clock.real_ns();
    let next_epoch = ws_lock
        .binding()
        .binding_epoch
        .checked_add(1)
        .ok_or_else(|| {
            Error::Store(beadroll_store::Error::Config(
                "board binding_epoch overflowed u64::MAX".to_owned(),
            ))
        })?;

    let mut next_binding = ws_lock.binding().clone();
    next_binding.replica = new_replica;
    next_binding.binding_epoch = next_epoch;
    next_binding.validate_serialized()?;

    let Some(old_diff_ref) = old_diff.as_ref() else {
        return Err(Error::Validation(
            "missing own-replica segment diff during rekey commit".to_owned(),
        ));
    };

    ws_lock.workspace().settings.git.check()?;
    let _staged = stage_rekey_locked(
        ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: next_epoch,
            archive_stamp,
            clear_uncertain_push: fetched.clear_uncertain,
            reemitted_lines: &reemitted_lines,
            install_old: &install_old,
            quarantine: &quarantine_files,
            truncate_old: &old_diff_ref.truncate_old,
            remove_old: &old_diff_ref.remove_old,
        },
    )?;

    if let Some(Fired::Error(code)) = ws_lock
        .workspace()
        .settings
        .failpoints
        .hit("rekey.before-commit")
    {
        return Err(Error::injected(code, "rekey.before-commit"));
    }
    ws_lock.workspace().settings.git.check()?;

    // Single commit point: atomically swap binding.json. If the post-rename directory flush fails,
    // `ws_lock.binding()` already reflects the committed `new_replica`/`next_epoch`, so we MUST
    // preserve the committed outcome as PendingRecovery rather than returning Err.
    let completion = match ws_lock.replace_binding(transport_lock, next_binding.clone()) {
        Ok(()) => finish_post_commit_under_ws_lock(
            by,
            fetched,
            transport_lock,
            ws_lock,
            deferred,
            merge_acc,
            warnings,
        ),
        Err(err)
            if ws_lock.binding().replica == new_replica
                && ws_lock.binding().binding_epoch == next_epoch =>
        {
            warnings.push(format!(
                "rekey committed new replica {new_replica}, but flushing binding.json failed ({err}); run `{}` to finish recovery",
                store.sync_command()
            ));
            BoardRekeyCompletion::PendingRecovery
        }
        Err(err) => return Err(err.into()),
    };

    Ok(CommittedRekey {
        old_replica,
        new_replica,
        binding: next_binding,
        reemitted: reemitted.into_inner(),
        checkpoints: checkpoints.into_inner(),
        quarantined: quarantined.into_inner(),
        completion,
    })
}

fn finish_post_commit_under_ws_lock(
    by: &dyn Transport,
    fetched: &FetchedForRekey,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    deferred: &Deferred,
    merge_acc: &mut BoardMergeAcc,
    warnings: &mut Vec<String>,
) -> BoardRekeyCompletion {
    let store = transport_lock.store();
    if let Some(Fired::Error(code)) = ws_lock
        .workspace()
        .settings
        .failpoints
        .hit("rekey.after-commit")
    {
        let err = Error::injected(code, "rekey.after-commit");
        warnings.push(format!(
            "rekey committed new replica {}, but promotion was interrupted ({err}); run `{}` to finish recovery",
            ws_lock.binding().replica,
            store.sync_command()
        ));
        return BoardRekeyCompletion::PendingRecovery;
    }

    if let Err(err) = recover_rekey_locked(ws_lock) {
        warnings.push(format!(
            "rekey committed new replica {}, but staging promotion did not finish ({err}); run `{}` to finish recovery",
            ws_lock.binding().replica,
            store.sync_command()
        ));
        return BoardRekeyCompletion::PendingRecovery;
    }

    let merge_result = (|| -> Result<(), Error> {
        let mut remote = by.open(transport_lock, SyncDirection::PullOnly)?;
        prune_contradicted_published_state(
            store.dir(),
            ws_lock,
            ws_lock.binding(),
            &fetched.listing,
        )?;
        let merge = merge_board_segments(
            &mut *remote,
            ws_lock.workspace(),
            &fetched.tip,
            ws_lock.binding(),
            &fetched.listing,
            BoardMergeScope::AllReplicas,
            merge_acc,
        )?;
        let meta = BoardMeta {
            last_sync: Some(ws_lock.workspace().settings.clock.real_utc_stamp()),
            published_state: Some(merge.published_state),
        };
        ws_lock.write_meta(&meta)?;
        transport_lock.clear_publication_dirty()?;
        Ok(())
    })();

    if let Err(err) = merge_result {
        warnings.push(format!(
            "rekey committed new replica {}, but post-commit reconciliation did not finish ({err}); run `{}`",
            ws_lock.binding().replica,
            store.sync_command()
        ));
        return BoardRekeyCompletion::PendingMerge;
    }

    match deferred.board_projection_locked_report(ws_lock) {
        Ok((_proj, Some(cache_err))) => {
            warnings.push(format!(
                "rekey committed, but failed to update board-projection cache: {cache_err}"
            ));
        }
        Ok((_proj, None)) => {}
        Err(refresh_err) => {
            warnings.push(format!(
                "rekey committed, but failed to refresh board-projection cache: {refresh_err}"
            ));
        }
    }

    BoardRekeyCompletion::Complete
}
