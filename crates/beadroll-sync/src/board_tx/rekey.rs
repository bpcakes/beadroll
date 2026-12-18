mod commit;
mod prep;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use beadroll_core::board::{
    BoardHistoricalGraph, BoardJournal, QuarantinedLine, RekeyedEvent, SegmentData,
    diff_replica_segments, plan_board_rekey,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::Deadline;
use beadroll_store::{
    BoardBinding, BoardStore, BoardTransportLock, BoardWsLock, ForceMode,
    read_board_segments_with_repair_nofollow_into, uuid7_at_millis,
};

use crate::board_sync::merge::{BoardMergeAcc, preflight_board_merge};
use crate::board_sync::probe::mint_board_replica;
use crate::board_sync::pull::{recover_pending_rekey_under_transport, verify_binding_unchanged};
use crate::error::Error;
use crate::link::{Link, MergeProgress, SyncDirection};
use crate::tx::{Deferred, with_board_lock_deferred};
use commit::{CommitInputs, PlannedRekey, commit_and_finish_rekey, merge_foreign_before_commit};
use prep::{
    FetchedForRekey, LocalHistorySummary, compute_install_old_segments, fetch_remote_for_rekey,
    read_local_segments_and_history_into,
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

    // Phase B + C (single ws.lock under transport.lock): read pre-merge history, merge foreign
    // replicas, plan against actual post-merge state, stage, commit binding.json, recover, finish.
    let mut merge_acc = BoardMergeAcc::default();
    let mut warnings = Vec::new();
    let committed =
        with_board_lock_deferred(store, effective_deadline, cancel, |ws_lock, deferred| {
            verify_binding_unchanged(ws_lock.binding(), &binding)?;
            let planned = plan_and_merge_foreign_under_ws_lock(
                store,
                &transport_lock,
                ws_lock,
                deferred,
                &fetched,
                &mut merge_acc,
            )?;
            commit_and_finish_rekey(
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

fn plan_and_merge_foreign_under_ws_lock(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    deferred: &Deferred,
    fetched: &FetchedForRekey,
    merge_acc: &mut BoardMergeAcc,
) -> Result<PlannedRekey, Error> {
    let old_replica = ws_lock.binding().replica;
    // Install RAII defer guards BEFORE reading so even mid-read errors drop outside ws.lock.
    let mut local_by_replica = deferred.hold_any(BTreeMap::<ReplicaId, Vec<SegmentData>>::new());
    let mut history = deferred.hold_any(BoardHistoricalGraph::new());
    let LocalHistorySummary {
        local_replicas,
        mut warnings,
    } = read_local_segments_and_history_into(
        store,
        &mut local_by_replica,
        &mut history,
        &fetched.remote_segments,
    )?;

    let local_old = local_by_replica
        .get(&old_replica)
        .map_or(&[][..], Vec::as_slice);
    let remote_old = fetched
        .remote_segments
        .get(&old_replica)
        .map_or(&[][..], Vec::as_slice);
    let old_diff = deferred.hold_slot(diff_replica_segments(local_old, remote_old));
    let Some(old_diff_ref) = old_diff.as_ref() else {
        return Err(Error::Validation(
            "missing own-replica segment diff during rekey".to_owned(),
        ));
    };

    // Preflight remote segment contiguity and destinations BEFORE touching disk.
    let removed_old_set: BTreeSet<String> = old_diff_ref.remove_old.iter().cloned().collect();
    preflight_board_merge(
        store,
        &fetched.tip,
        &fetched.listing,
        old_replica,
        &removed_old_set,
    )?;

    // Merge foreign replicas BEFORE building the surviving projection so the plan's surviving
    // foreign view matches the actual foreign merge by construction, and a post-commit crash never
    // leaves displaced foreign segments canonical for an immediate offline write.
    merge_foreign_before_commit(
        store,
        fetched,
        old_replica,
        transport_lock,
        ws_lock,
        merge_acc,
    )?;

    let mut post_merge = deferred.hold_any(BTreeMap::<ReplicaId, Vec<SegmentData>>::new());
    read_board_segments_with_repair_nofollow_into(store.workspace(), &mut post_merge)?;

    let mut held = deferred.hold_board_journal(BoardJournal::new(), store);
    for seg in remote_old {
        held.add_segment(&seg.bytes, old_replica, &seg.file);
        history.record_post_merge_segment(old_replica, &seg.bytes);
    }
    for (&rep, segs) in post_merge.iter() {
        if rep != old_replica {
            for seg in segs {
                held.add_segment(&seg.bytes, rep, &seg.file);
                history.record_post_merge_segment(rep, &seg.bytes);
            }
        }
    }
    let surviving_guard = deferred.replay_board_journal(held, store);
    let Some(surviving) = surviving_guard.as_ref() else {
        return Err(Error::Validation(
            "missing surviving board projection during rekey".to_owned(),
        ));
    };

    let mut avoid = local_replicas;
    avoid.insert(old_replica);
    avoid.extend(fetched.remote_segments.keys().copied());
    avoid.extend(fetched.remote_replicas.iter().copied());
    avoid.extend(post_merge.keys().copied());
    let new_replica = mint_board_replica(&avoid)?;

    let plan = plan_board_rekey(
        surviving,
        old_replica,
        new_replica,
        old_diff_ref,
        &mut history,
        uuid7_at_millis,
    );
    let install_old = compute_install_old_segments(local_old, remote_old, old_diff_ref);
    push_plan_warnings(&plan, &mut warnings);

    let Some(old_diff) = old_diff.into_inner() else {
        return Err(Error::Validation(
            "missing own-replica segment diff during rekey".to_owned(),
        ));
    };
    Ok(PlannedRekey {
        old_replica,
        plan,
        old_diff,
        install_old,
        warnings,
    })
}

fn push_plan_warnings(plan: &beadroll_core::board::BoardRekeyPlan, warnings: &mut Vec<String>) {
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
}
