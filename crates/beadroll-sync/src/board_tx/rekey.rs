use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use beadroll_core::board::{
    BoardJournal, BoardRekeyPlan, QuarantinedLine, RekeyedEvent, ReplicaSegmentDiff,
    ReplicaSegmentRelation, SegmentData, collect_historical_deps, diff_replica_segments,
    plan_board_rekey,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, Fired, ForceMode,
    RekeyClearUncertain, RekeyStageSpec, StagedQuarantineFile, board_segment_files,
    complete_board_prefix, read_board_fork_history_files, recover_rekey_locked, relative,
    repair_board_tail, stage_rekey_locked, uuid7,
};

use crate::board_sync::ack::prune_contradicted_published_state;
use crate::board_sync::merge::{BoardMergeAcc, merge_board_segments};
use crate::board_sync::probe::{mint_board_replica, utc_now};
use crate::board_sync::pull::{
    ReconciledUncertain, fetch_and_list_round, reconcile_uncertain_push, verify_binding_unchanged,
};
use crate::error::Error;
use crate::link::{Link, MergeProgress, SyncDirection};
use crate::synchronise::Rebuild;
use crate::tx::{Deferred, with_board_lock_deferred};

const MAX_FORK_HISTORY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct BoardRekeyOutcome {
    pub old_replica: ReplicaId,
    pub new_replica: ReplicaId,
    pub binding: BoardBinding,
    pub reemitted: Vec<RekeyedEvent>,
    pub checkpoints: Vec<EventId>,
    pub quarantined: Vec<QuarantinedLine>,
    pub pulled: i64,
    pub forks: Vec<String>,
    pub repacked: bool,
    pub rebuilt: Option<String>,
    pub warnings: Vec<String>,
}

struct FetchedForRekey {
    tip: Oid,
    listing: Vec<TreeEntry>,
    remote_segments: BTreeMap<ReplicaId, Vec<SegmentData>>,
    clear_uncertain: RekeyClearUncertain,
    rebuilt: Option<String>,
}

struct PlannedRekey {
    old_replica: ReplicaId,
    plan: BoardRekeyPlan,
    old_diff: ReplicaSegmentDiff,
}

struct CommittedRekey {
    old_replica: ReplicaId,
    new_replica: ReplicaId,
    binding: BoardBinding,
    reemitted: Vec<RekeyedEvent>,
    checkpoints: Vec<EventId>,
    quarantined: Vec<QuarantinedLine>,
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
    let binding = transport_lock.binding().clone();

    // Phase A (outside ws.lock, under transport.lock): fetch fresh tip and read remote segments.
    let fetched = fetch_remote_for_rekey(store, &transport_lock, &binding, force)?;

    // Phase B + C (single ws.lock under transport.lock): plan, stage, commit binding.json,
    // promote recovery, merge remote as foreign, update meta.json, and refresh cache.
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

    let repacked = if merge_acc.progress == MergeProgress::Merged {
        let mut maint_link = Link::new_board(&transport_lock, SyncDirection::PullOnly)?;
        match maint_link.maintain_board() {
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
        historical_deps,
        local_replicas,
    } = read_local_segments_and_history(store)?;

    let mut held = deferred.hold_board_journal(BoardJournal::new());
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
    for (&rep, l_segs) in &local_by_replica {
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
    let old_diff = diff_replica_segments(local_old, remote_old);

    let mut avoid = local_replicas;
    avoid.insert(old_replica);
    avoid.extend(fetched.remote_segments.keys().copied());
    let new_replica = mint_board_replica(&avoid)?;

    let plan = plan_board_rekey(
        surviving,
        old_replica,
        new_replica,
        &old_diff,
        historical_deps,
        || uuid7(&ws_lock.workspace().settings.clock),
    );
    Ok(PlannedRekey {
        old_replica,
        plan,
        old_diff,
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
    } = inputs.planned;
    let new_replica = plan.new_replica;
    let archive_stamp = ws_lock.workspace().settings.clock.real_ns();
    let quarantine_files = group_quarantined_files(&plan.quarantined, archive_stamp);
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

    ws_lock.workspace().settings.git.check()?;
    let _staged = stage_rekey_locked(
        ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: next_epoch,
            archive_stamp,
            clear_uncertain_push: inputs.fetched.clear_uncertain,
            reemitted_lines: &plan.reemitted_lines,
            quarantine: &quarantine_files,
            truncate_old: &old_diff.truncate_old,
            remove_old: &old_diff.remove_old,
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

    // Single commit point: atomically swap binding.json.
    ws_lock.replace_binding(transport_lock, next_binding.clone())?;

    if let Some(Fired::Error(code)) = ws_lock
        .workspace()
        .settings
        .failpoints
        .hit("rekey.after-commit")
    {
        return Err(Error::injected(code, "rekey.after-commit"));
    }

    let _ = recover_rekey_locked(ws_lock)?;

    // Old replica is now foreign: merge remote tree immediately under the same ws.lock.
    let mut merge_link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    prune_contradicted_published_state(
        inputs.store.dir(),
        ws_lock,
        ws_lock.binding(),
        &inputs.fetched.listing,
    )?;
    let merge = merge_board_segments(
        &mut merge_link,
        &inputs.fetched.tip,
        ws_lock.binding(),
        &inputs.fetched.listing,
        merge_acc,
    )?;
    let meta = BoardMeta {
        last_sync: Some(utc_now(&ws_lock.workspace().settings.clock)),
        published_state: Some(merge.published_state),
    };
    ws_lock.write_meta(&meta)?;
    if let Some(lock) = merge_link.board_transport_lock() {
        let _ = lock.clear_publication_dirty();
    }
    drop(merge_link);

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

    Ok(CommittedRekey {
        old_replica,
        new_replica,
        binding: next_binding,
        reemitted: plan.reemitted,
        checkpoints: plan.checkpoints,
        quarantined: plan.quarantined,
    })
}

struct FetchedOnce {
    tip: Oid,
    listing: Vec<TreeEntry>,
    remote_segments: BTreeMap<ReplicaId, Vec<SegmentData>>,
    clear_uncertain: RekeyClearUncertain,
}

struct LocalSegmentsAndHistory {
    local_by_replica: BTreeMap<ReplicaId, Vec<SegmentData>>,
    historical_deps: BTreeMap<EventId, Box<[EventId]>>,
    local_replicas: BTreeSet<ReplicaId>,
}

fn fetch_remote_for_rekey(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    binding: &BoardBinding,
    force: ForceMode,
) -> Result<FetchedForRekey, Error> {
    let mut link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    let mut rebuild = Rebuild::Available;
    loop {
        match fetch_remote_once(store, &mut link, binding, force) {
            Ok(once) => {
                return Ok(FetchedForRekey {
                    tip: once.tip,
                    listing: once.listing,
                    remote_segments: once.remote_segments,
                    clear_uncertain: once.clear_uncertain,
                    rebuilt: link.rebuilt.clone(),
                });
            }
            Err(err) if rebuild.consume_for_damage(&err) => {
                link.rebuild()?;
            }
            Err(err) => return Err(err),
        }
    }
}

fn fetch_remote_once(
    store: &BoardStore,
    link: &mut Link<'_>,
    binding: &BoardBinding,
    force: ForceMode,
) -> Result<FetchedOnce, Error> {
    let (round_tip, listing) = fetch_and_list_round(store, link, binding, None)?;
    let tip = round_tip.into_oid();
    let reconciled = reconcile_uncertain_push(link, binding, &tip, store.dir())?;
    let clear_uncertain = match reconciled {
        ReconciledUncertain::None => RekeyClearUncertain::Keep,
        ReconciledUncertain::AcceptedClear(_) | ReconciledUncertain::DisplacedClear(_) => {
            RekeyClearUncertain::Clear
        }
        ReconciledUncertain::StillInFlight(_) | ReconciledUncertain::Stale => match force {
            ForceMode::Safe => {
                return Err(Error::Store(beadroll_store::Error::Config(
                    "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force` to rekey"
                        .to_owned(),
                )));
            }
            ForceMode::Force => RekeyClearUncertain::Clear,
        },
    };

    let mut remote_segments: BTreeMap<ReplicaId, Vec<SegmentData>> = BTreeMap::new();
    for entry in &listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind != JournalOrder::Sequenced {
            continue;
        }
        let blob = link.blob(&tip, &entry.oid)?;
        let bytes = complete_board_prefix(&blob);
        remote_segments
            .entry(parsed.replica)
            .or_default()
            .push(SegmentData {
                file: parsed.file.to_owned(),
                bytes,
            });
    }
    for segs in remote_segments.values_mut() {
        segs.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    }
    Ok(FetchedOnce {
        tip,
        listing,
        remote_segments,
        clear_uncertain,
    })
}

fn read_local_segments_and_history(store: &BoardStore) -> Result<LocalSegmentsAndHistory, Error> {
    let ws = store.workspace();
    let mut local_by_replica: BTreeMap<ReplicaId, Vec<SegmentData>> = BTreeMap::new();
    let mut historical_deps: BTreeMap<EventId, Box<[EventId]>> = BTreeMap::new();
    let mut local_replicas: BTreeSet<ReplicaId> = BTreeSet::new();

    for path in board_segment_files(ws)? {
        ws.settings.git.check()?;
        let rel = relative(ws, &path);
        let Some(parsed) = JournalPath::canonical(&rel) else {
            continue;
        };
        if parsed.kind != JournalOrder::Sequenced {
            continue;
        }
        repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints)?;
        let bytes = beadroll_store::read(&path)?;
        collect_historical_deps(parsed.replica, &bytes, &mut historical_deps);
        local_replicas.insert(parsed.replica);
        local_by_replica
            .entry(parsed.replica)
            .or_default()
            .push(SegmentData {
                file: parsed.file.to_owned(),
                bytes,
            });
    }
    for segs in local_by_replica.values_mut() {
        segs.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    }

    let (fork_files, fork_replicas) = read_board_fork_history_files(ws, MAX_FORK_HISTORY_BYTES);
    local_replicas.extend(fork_replicas);
    for (replica, buf) in fork_files {
        collect_historical_deps(replica, &buf, &mut historical_deps);
    }
    Ok(LocalSegmentsAndHistory {
        local_by_replica,
        historical_deps,
        local_replicas,
    })
}

fn group_quarantined_files(
    quarantined: &[QuarantinedLine],
    archive_stamp: i128,
) -> Vec<StagedQuarantineFile> {
    let mut by_file: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for item in quarantined {
        let buf = by_file.entry(item.file.as_str()).or_default();
        buf.extend_from_slice(&item.raw);
        buf.push(b'\n');
    }
    by_file
        .into_iter()
        .map(|(file, bytes)| StagedQuarantineFile {
            file_name: format!("{file}.fork-{archive_stamp}-quarantined"),
            bytes,
        })
        .collect()
}
