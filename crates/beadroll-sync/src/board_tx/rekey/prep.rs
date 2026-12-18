use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{BoardHistoricalGraph, QuarantinedLine, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardStore, BoardTransportLock, ForceMode, RekeyClearUncertain,
    StagedQuarantineFile, complete_board_prefix, read_board_segments_with_repair_nofollow_into,
    stream_board_fork_history,
};

use crate::board_sync::pull::{
    ReconciledUncertain, fetch_and_list_round, reconcile_uncertain_push,
};
use crate::error::Error;
use crate::link::{Link, SyncDirection};
use crate::synchronise::Rebuild;

pub(super) struct FetchedForRekey {
    pub(super) tip: Oid,
    pub(super) listing: Vec<TreeEntry>,
    pub(super) remote_segments: BTreeMap<ReplicaId, Vec<SegmentData>>,
    pub(super) remote_replicas: BTreeSet<ReplicaId>,
    pub(super) clear_uncertain: RekeyClearUncertain,
    pub(super) rebuilt: Option<String>,
}

pub(super) struct LocalHistorySummary {
    pub(super) local_replicas: BTreeSet<ReplicaId>,
    pub(super) warnings: Vec<String>,
}

struct FetchedOnce {
    tip: Oid,
    listing: Vec<TreeEntry>,
    remote_segments: BTreeMap<ReplicaId, Vec<SegmentData>>,
    remote_replicas: BTreeSet<ReplicaId>,
    clear_uncertain: RekeyClearUncertain,
}

pub(super) fn fetch_remote_for_rekey(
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
                    remote_replicas: once.remote_replicas,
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
        ReconciledUncertain::StillInFlight(_) => match force {
            ForceMode::Safe => {
                return Err(Error::Store(beadroll_store::Error::Config(
                    "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force` to rekey"
                        .to_owned(),
                )));
            }
            ForceMode::Force => RekeyClearUncertain::Clear,
        },
        ReconciledUncertain::Stale => match force {
            ForceMode::Safe => {
                return Err(Error::Store(beadroll_store::Error::Config(
                    "board store has a stale or corrupt uncertain-push.json from a prior binding; pass `--force` to rekey or run `bead board rebind --force` to clear it"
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
    let remote_replicas = link.listed_board_replicas();
    Ok(FetchedOnce {
        tip,
        listing,
        remote_segments,
        remote_replicas,
        clear_uncertain,
    })
}

pub(super) fn read_local_segments_and_history_into(
    store: &BoardStore,
    local_by_replica: &mut BTreeMap<ReplicaId, Vec<SegmentData>>,
    history: &mut BoardHistoricalGraph,
    remote_segments: &BTreeMap<ReplicaId, Vec<SegmentData>>,
) -> Result<LocalHistorySummary, Error> {
    let ws = store.workspace();
    read_board_segments_with_repair_nofollow_into(ws, local_by_replica)?;
    let mut local_replicas: BTreeSet<ReplicaId> = BTreeSet::new();

    for (&replica, segments) in local_by_replica.iter() {
        local_replicas.insert(replica);
        for seg in segments {
            history.record_local_segment(replica, &seg.bytes);
        }
    }

    let scan = stream_board_fork_history(ws, |replica, line| {
        history.record_fork_line(replica, line);
    });
    if !scan.unreadable_archives.is_empty() {
        return Err(Error::Store(beadroll_store::Error::Config(format!(
            "cannot safely rekey with unreadable fork history archive(s): {}",
            scan.unreadable_archives.join("; ")
        ))));
    }
    local_replicas.extend(scan.replicas);

    // Record freshly fetched remote home records strictly for conflict and byte-identical
    // rotated-segment deduplication (never mixed into local historical `deps_slice`).
    for (&replica, segments) in remote_segments {
        for seg in segments {
            history.record_remote_segment(replica, &seg.bytes);
        }
    }

    Ok(LocalHistorySummary {
        local_replicas,
        warnings: scan.warnings,
    })
}

pub(super) fn compute_install_old_segments(
    local_old: &[SegmentData],
    remote_old: &[SegmentData],
    old_diff: &beadroll_core::board::ReplicaSegmentDiff,
) -> Vec<SegmentData> {
    let local_by_file: BTreeMap<&str, &[u8]> = local_old
        .iter()
        .map(|s| (s.file.as_str(), s.bytes.as_slice()))
        .collect();
    let trunc_by_file: BTreeMap<&str, usize> = old_diff
        .truncate_old
        .iter()
        .filter_map(|t| {
            usize::try_from(t.keep_len)
                .ok()
                .map(|k| (t.file.as_str(), k))
        })
        .collect();
    let removed: BTreeSet<&str> = old_diff.remove_old.iter().map(String::as_str).collect();

    let mut install = Vec::new();
    for seg in remote_old {
        let post_cleanup: Option<&[u8]> = if removed.contains(seg.file.as_str()) {
            None
        } else if let Some(&keep_len) = trunc_by_file.get(seg.file.as_str()) {
            local_by_file
                .get(seg.file.as_str())
                .and_then(|bytes| bytes.get(..keep_len))
        } else {
            local_by_file.get(seg.file.as_str()).copied()
        };
        if post_cleanup != Some(seg.bytes.as_slice()) {
            install.push(seg.clone());
        }
    }
    install
}

pub(super) fn group_quarantined_files(
    quarantined: &[QuarantinedLine],
) -> Vec<StagedQuarantineFile> {
    let mut by_file: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for item in quarantined {
        let buf = by_file.entry(item.file.as_str()).or_default();
        buf.extend_from_slice(&item.raw);
        buf.push(b'\n');
    }
    by_file
        .into_iter()
        .map(|(source_segment, bytes)| StagedQuarantineFile {
            source_segment: source_segment.to_owned(),
            bytes,
        })
        .collect()
}
