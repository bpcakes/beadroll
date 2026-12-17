mod prep;

use std::collections::BTreeSet;
use std::sync::Arc;

use beadroll_core::board::{
    BoardJournal, BoardRekeyPlan, QuarantinedLine, RekeyedEvent, ReplicaSegmentDiff,
    ReplicaSegmentRelation, diff_replica_segments, plan_board_rekey,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::Deadline;
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, Fired, ForceMode,
    RekeyStageSpec, recover_rekey_locked, stage_rekey_locked, uuid7_at_millis,
};

use crate::board_sync::ack::prune_contradicted_published_state;
use crate::board_sync::merge::{
    BoardMergeAcc, BoardMergeScope, merge_board_segments, preflight_board_merge,
};
use crate::board_sync::probe::{mint_board_replica, utc_now};
use crate::board_sync::pull::{recover_pending_rekey_under_transport, verify_binding_unchanged};
use crate::error::Error;
use crate::link::{Link, MergeProgress, SyncDirection};
use crate::tx::{Deferred, with_board_lock_deferred};
use prep::{
    FetchedForRekey, LocalSegmentsAndHistory, fetch_remote_for_rekey, group_quarantined_files,
    read_local_segments_and_history,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardRekeyCompletion {
    Complete,
    PendingRecovery,
    PendingMerge,
}

#[derive(Debug)]
pub struct BoardRekeyOutcome {
    pub old_replica: ReplicaId,
    pub new_replica: ReplicaId,
    pub binding: BoardBinding,
    pub reemitted: Vec<RekeyedEvent>,
    pub checkpoints: Vec<EventId>,
    pub quarantined: Vec<QuarantinedLine>,
    pub completion: BoardRekeyCompletion,
    pub pulled: i64,
    pub forks: Vec<String>,
    pub repacked: bool,
    pub rebuilt: Option<String>,
    pub warnings: Vec<String>,
}

struct PlannedRekey {
    old_replica: ReplicaId,
    plan: BoardRekeyPlan,
    old_diff: ReplicaSegmentDiff,
    warnings: Vec<String>,
}

struct CommittedRekey {
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    binding: BoardBinding,
    reemitted: Vec<RekeyedEvent>,
    checkpoints: Vec<EventId>,
    quarantined: Vec<QuarantinedLine>,
    completion: BoardRekeyCompletion,
}

pub fn rekey_board(
    store: &BoardStore,
    force: ForceMode,
    lock_deadline: Deadline,
) -> Result<BoardRekeyOutcome, Error> {
    let git_env = &store.workspace().settings.git;
    git_env.check()?;
    let effective_deadline = lock_deadline.min(git_env.deadline());
    let cancel = git_env.cancellation().map(Arc::as_ref);

    let mut transport_lock = store.lock_transport(effective_deadline, cancel)?;
    recover_pending_rekey_under_transport(store, &transport_lock, effective_deadline, cancel)?;
    let binding = transport_lock.binding().clone();

    // Phase A (outside ws.lock, under transport.lock): fetch fresh tip and read remote segments.
    let fetched = fetch_remote_for_rekey(store, &transport_lock, &binding, force)?;

    // Phase B + C (single ws.lock under transport.lock): plan, preflight, stage, commit
    // binding.json, promote recovery, merge remote as foreign, update meta.json, refresh cache.
    let mut merge_acc = BoardMergeAcc::default();
    let mut warnings = Vec::new();
    let committed =
        with_board_lock_deferred(store, effective_deadline, cancel, |ws_lock, deferred| {
            verify_binding_unchanged(ws_lock.binding(), &binding)?;
            let planned = plan_under_ws_lock(store, ws_lock, deferred, &fetched)?;
            commit_and_merge_rekey(
                CommitInputs {
                    store,
                    fetched: &fetched,
                    planned,
                },
                &mut transport_lock,
                ws_lock,
                deferred,
                &mut merge_acc,
                &mut warnings,
            )
        })?;

    let repacked = if committed.completion == BoardRekeyCompletion::Complete
        && merge_acc.progress == MergeProgress::Merged
    {
        match Link::new_board(&transport_lock, SyncDirection::PullOnly)
            .and_then(|mut link| link.maintain_board())
        {
            Ok(repacked) => repacked,
            Err(err) => {
                warnings.push(format!(
                    "rekey committed, but local sync.git maintenance failed: {err}"
                ));
                false
            }
        }
    } else {
        false
    };

    Ok(BoardRekeyOutcome {
        old_replica: committed.old_replica,
        new_replica: committed.new_replica,
        binding: committed.binding,
        reemitted: committed.reemitted,
        checkpoints: committed.checkpoints,
        quarantined: committed.quarantined,
        completion: committed.completion,
        pulled: merge_acc.pulled,
        forks: merge_acc.forks,
        repacked,
        rebuilt: fetched.rebuilt,
        warnings,
    })
}

fn plan_under_ws_lock(
    store: &BoardStore,
    ws_lock: &BoardWsLock<'_>,
    deferred: &Deferred,
    fetched: &FetchedForRekey,
) -> Result<PlannedRekey, Error> {
    let old_replica = ws_lock.binding().replica;
    let LocalSegmentsAndHistory {
        local_by_replica,
        history,
        local_replicas,
        mut warnings,
    } = read_local_segments_and_history(store)?;
    // Wrap large local buffers and historical graph in RAII defer guards immediately so even early
    // `?` returns never drop them under `ws.lock`.
    let local_by_replica = deferred.hold_any(local_by_replica);
    let mut history = deferred.hold_any(history);

    let mut held = deferred.hold_board_journal(BoardJournal::new(), store);
    for (&rep, r_segs) in &fetched.remote_segments {
        if rep == old_replica {
            for seg in r_segs {
                held.add_segment(&seg.bytes, rep, &seg.file);
            }
            continue;
        }
        let l_segs = local_by_replica.get(&rep).map_or(&[][..], Vec::as_slice);
        let diff = diff_replica_segments(l_segs, r_segs);
        let chosen = match diff.relation {
            ReplicaSegmentRelation::LocalExtendsRemote => l_segs,
            ReplicaSegmentRelation::MatchesOrBehindRemote | ReplicaSegmentRelation::Diverged => {
                r_segs.as_slice()
            }
        };
        for seg in chosen {
            held.add_segment(&seg.bytes, rep, &seg.file);
        }
    }
    for (&rep, l_segs) in local_by_replica.iter() {
        if rep != old_replica && !fetched.remote_segments.contains_key(&rep) {
            for seg in l_segs {
                held.add_segment(&seg.bytes, rep, &seg.file);
            }
        }
    }

    let surviving_guard = deferred.replay_board_journal(held, store);
    let Some(surviving) = surviving_guard.as_ref() else {
        return Err(Error::Validation(
            "missing surviving board projection during rekey".to_owned(),
        ));
    };

    let local_old = local_by_replica
        .get(&old_replica)
        .map_or(&[][..], Vec::as_slice);
    let remote_old = fetched
        .remote_segments
        .get(&old_replica)
        .map_or(&[][..], Vec::as_slice);
    let old_diff = deferred.hold_slot(diff_replica_segments(local_old, remote_old));

    let mut avoid = local_replicas;
    avoid.insert(old_replica);
    avoid.extend(fetched.remote_segments.keys().copied());
    let new_replica = mint_board_replica(&avoid)?;

    let Some(old_diff_ref) = old_diff.as_ref() else {
        return Err(Error::Validation(
            "missing own-replica segment diff during rekey".to_owned(),
        ));
    };
    let plan = plan_board_rekey(
        surviving,
        old_replica,
        new_replica,
        old_diff_ref,
        &mut history,
        uuid7_at_millis,
    );

    let published_reemitted = plan.reemitted_published_count();
    if published_reemitted > 0 {
        warnings.push(format!(
            "re-emitted {published_reemitted} previously published event(s) that were stranded by a missing foreign ancestor; if that ancestor later returns, the old replica's original copies may reappear alongside the re-emitted copies"
        ));
    }
    if plan.degraded_await_stripped > 0 {
        warnings.push(format!(
            "stripped unrecognized await delta fields while preserving message body on {} recovered event(s)",
            plan.degraded_await_stripped
        ));
    }

    let Some(old_diff) = old_diff.into_inner() else {
        return Err(Error::Validation(
            "missing own-replica segment diff during rekey".to_owned(),
        ));
    };
    Ok(PlannedRekey {
        old_replica,
        plan,
        old_diff,
        warnings,
    })
}

struct CommitInputs<'a> {
    store: &'a BoardStore,
    fetched: &'a FetchedForRekey,
    planned: PlannedRekey,
}

fn commit_and_merge_rekey(
    inputs: CommitInputs<'_>,
    transport_lock: &mut BoardTransportLock<'_>,
    ws_lock: &mut BoardWsLock<'_>,
    deferred: &Deferred,
    merge_acc: &mut BoardMergeAcc,
    warnings: &mut Vec<String>,
) -> Result<CommittedRekey, Error> {
    let PlannedRekey {
        old_replica,
        plan,
        old_diff,
        warnings: plan_warnings,
    } = inputs.planned;
    warnings.extend(plan_warnings);

    // Defer large copy/staging buffers across every return path (including early errors).
    let old_diff = deferred.hold_slot(old_diff);
    let reemitted_lines = deferred.hold_any(plan.reemitted_lines);
    let quarantine_files = deferred.hold_any(group_quarantined_files(&plan.quarantined));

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

    // Preflight remote segment contiguity and destination paths BEFORE mutating disk.
    let removed_old_set: BTreeSet<String> = old_diff_ref.remove_old.iter().cloned().collect();
    preflight_board_merge(
        inputs.store,
        &inputs.fetched.tip,
        &inputs.fetched.listing,
        old_replica,
        &removed_old_set,
    )?;

    // Merge foreign replicas BEFORE committing binding.json so a crash after `replace_binding`
    // never leaves displaced foreign segments canonical for an immediate offline write.
    merge_foreign_before_commit(
        inputs.store,
        inputs.fetched,
        old_replica,
        transport_lock,
        ws_lock,
        merge_acc,
    )?;

    ws_lock.workspace().settings.git.check()?;
    let _staged = stage_rekey_locked(
        ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: next_epoch,
            archive_stamp,
            clear_uncertain_push: inputs.fetched.clear_uncertain,
            reemitted_lines: &reemitted_lines,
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

    // Single commit point: atomically swap binding.json. If the post-rename directory flush fails,
    // `ws_lock.binding()` already reflects the committed `new_replica`/`next_epoch`, so we MUST
    // preserve the committed outcome as PendingRecovery rather than returning Err.
    let completion = match ws_lock.replace_binding(transport_lock, next_binding.clone()) {
        Ok(()) => finish_post_commit_under_ws_lock(
            inputs.store,
            inputs.fetched,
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
                "rekey committed new replica {new_replica}, but flushing binding.json failed ({err}); run `bead board sync` to finish recovery"
            ));
            BoardRekeyCompletion::PendingRecovery
        }
        Err(err) => return Err(err.into()),
    };

    Ok(CommittedRekey {
        old_replica,
        new_replica,
        binding: next_binding,
        reemitted: plan.reemitted,
        checkpoints: plan.checkpoints,
        quarantined: plan.quarantined,
        completion,
    })
}

fn merge_foreign_before_commit(
    store: &BoardStore,
    fetched: &FetchedForRekey,
    old_replica: ReplicaId,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    merge_acc: &mut BoardMergeAcc,
) -> Result<(), Error> {
    prune_contradicted_published_state(store.dir(), ws_lock, ws_lock.binding(), &fetched.listing)?;
    let mut pre_merge_link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    let _ = merge_board_segments(
        &mut pre_merge_link,
        &fetched.tip,
        ws_lock.binding(),
        &fetched.listing,
        BoardMergeScope::ForeignOnly(old_replica),
        merge_acc,
    )?;
    Ok(())
}

fn finish_post_commit_under_ws_lock(
    store: &BoardStore,
    fetched: &FetchedForRekey,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    deferred: &Deferred,
    merge_acc: &mut BoardMergeAcc,
    warnings: &mut Vec<String>,
) -> BoardRekeyCompletion {
    if let Some(Fired::Error(code)) = ws_lock
        .workspace()
        .settings
        .failpoints
        .hit("rekey.after-commit")
    {
        let err = Error::injected(code, "rekey.after-commit");
        warnings.push(format!(
            "rekey committed new replica {}, but promotion was interrupted ({err}); run `bead board sync` to finish recovery",
            ws_lock.binding().replica
        ));
        return BoardRekeyCompletion::PendingRecovery;
    }

    if let Err(err) = recover_rekey_locked(ws_lock) {
        warnings.push(format!(
            "rekey committed new replica {}, but staging promotion did not finish ({err}); run `bead board sync` to finish recovery",
            ws_lock.binding().replica
        ));
        return BoardRekeyCompletion::PendingRecovery;
    }

    let merge_result = (|| -> Result<(), Error> {
        let mut merge_link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
        prune_contradicted_published_state(
            store.dir(),
            ws_lock,
            ws_lock.binding(),
            &fetched.listing,
        )?;
        let merge = merge_board_segments(
            &mut merge_link,
            &fetched.tip,
            ws_lock.binding(),
            &fetched.listing,
            BoardMergeScope::AllReplicas,
            merge_acc,
        )?;
        let meta = BoardMeta {
            last_sync: Some(utc_now(&ws_lock.workspace().settings.clock)),
            published_state: Some(merge.published_state),
        };
        ws_lock.write_meta(&meta)?;
        if let Some(lock) = merge_link.board_transport_lock() {
            lock.clear_publication_dirty()?;
        }
        Ok(())
    })();

    if let Err(err) = merge_result {
        warnings.push(format!(
            "rekey committed new replica {}, but post-commit foreign merge did not finish ({err}); run `bead board sync`",
            ws_lock.binding().replica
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
