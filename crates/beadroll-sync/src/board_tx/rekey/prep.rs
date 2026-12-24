use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{QuarantinedLine, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardStore, BoardTransportLock, ForceMode, RekeyClearUncertain,
    StagedQuarantineFile, complete_board_prefix, dir_entries,
    read_board_segments_with_repair_nofollow_into,
};

use crate::board_sync::pull::{ReconciledUncertain, fetch_published, reconcile_uncertain_push};
use crate::board_sync::transport::Transport;
use crate::error::Error;
use crate::link::SyncDirection;

pub(super) struct FetchedForRekey {
    pub(super) tip: Oid,
    pub(super) listing: Vec<TreeEntry>,
    pub(super) remote_old: Vec<SegmentData>,
    pub(super) remote_replicas: BTreeSet<ReplicaId>,
    pub(super) clear_uncertain: RekeyClearUncertain,
}

pub(super) fn fetch_remote_for_rekey(
    by: &dyn Transport,
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    binding: &BoardBinding,
    force: ForceMode,
) -> Result<FetchedForRekey, Error> {
    let mut remote = by.open(transport_lock, SyncDirection::PullOnly)?;
    let (tip, listing) = fetch_published(transport_lock, &mut *remote)?;
    let reconciled = reconcile_uncertain_push(&mut *remote, binding, &tip, store.dir())?;
    let clear_uncertain = match reconciled {
        ReconciledUncertain::None => RekeyClearUncertain::Keep,
        ReconciledUncertain::AcceptedClear(_) | ReconciledUncertain::DisplacedClear(_) => {
            RekeyClearUncertain::Clear
        }
        ReconciledUncertain::StillInFlight(_) => match force {
            ForceMode::Safe => {
                return Err(Error::Store(beadroll_store::Error::Config(format!(
                    "board has an unreconciled uncertain push (uncertain-push.json); run `{}` or pass `--force` to rekey",
                    store.sync_command()
                ))));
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

    let mut remote_old = Vec::new();
    for entry in &listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind != JournalOrder::Sequenced || parsed.replica != binding.replica {
            continue;
        }
        let blob = remote.segment(&tip, &entry.oid)?;
        remote_old.push(SegmentData {
            file: parsed.file.to_owned(),
            bytes: complete_board_prefix(&blob),
        });
    }
    remote_old.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    Ok(FetchedForRekey {
        tip,
        listing,
        remote_old,
        remote_replicas: remote.replicas(),
        clear_uncertain,
    })
}

pub(super) fn read_post_merge_segments_and_replicas_into(
    store: &BoardStore,
    post_merge: &mut BTreeMap<ReplicaId, Vec<SegmentData>>,
) -> Result<BTreeSet<ReplicaId>, Error> {
    let ws = store.workspace();
    read_board_segments_with_repair_nofollow_into(ws, post_merge)?;
    let mut local_replicas: BTreeSet<ReplicaId> = post_merge.keys().copied().collect();
    for entry in dir_entries(&ws.events_dir)? {
        if let Some(rep) = entry
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(ReplicaId::parse)
        {
            local_replicas.insert(rep);
        }
    }
    Ok(local_replicas)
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use beadroll_core::board::DEFAULT_BOARD_REF;
    use beadroll_git::{Deadline, ObjectFormat};
    use beadroll_test_support::{plumbing_in, replace_loose_object, unpack_objects};

    use super::*;
    use crate::board_sync::init_board;
    use crate::board_sync::tests_support::{
        TestDir, default_init_req, detached_settings, init_remote, init_sha1_checkout,
    };
    use crate::link::Git;

    fn git_remote(remote: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> String {
        plumbing_in(remote, args, stdin_bytes).trim().to_owned()
    }

    fn publish_segments(
        remote: &Path,
        own: ReplicaId,
        empty_rep: ReplicaId,
        foreign: ReplicaId,
    ) -> (String, String) {
        let parent_tip = git_remote(remote, &["rev-parse", DEFAULT_BOARD_REF], None);
        let manifest_oid = git_remote(
            remote,
            &["rev-parse", &format!("{parent_tip}:manifest.json")],
            None,
        );
        let empty_tree = git_remote(remote, &["mktree"], Some(b""));
        let blob =
            |bytes: &[u8]| git_remote(remote, &["hash-object", "-w", "--stdin"], Some(bytes));
        let own_oid = blob(b"{}\n");
        let foreign_oid = blob(b"{\"foreign\":true}\n");
        let first = format!("100644 blob {own_oid}\t000001.jsonl\n");
        let own_tree = git_remote(remote, &["mktree"], Some(first.as_bytes()));
        let foreign_tree = git_remote(
            remote,
            &["mktree"],
            Some(format!("{first}100644 blob {foreign_oid}\t000002.jsonl\n").as_bytes()),
        );
        let events_tree = git_remote(
            remote,
            &["mktree"],
            Some(
                format!(
                    "040000 tree {empty_tree}\t{empty_rep}\n040000 tree {own_tree}\t{own}\n040000 tree {foreign_tree}\t{foreign}\n"
                )
                .as_bytes(),
            ),
        );
        let root_tree = git_remote(
            remote,
            &["mktree"],
            Some(
                format!(
                    "040000 tree {events_tree}\tevents\n100644 blob {manifest_oid}\tmanifest.json\n"
                )
                .as_bytes(),
            ),
        );
        let commit = git_remote(
            remote,
            &[
                "commit-tree",
                &root_tree,
                "-p",
                &parent_tip,
                "-m",
                "replica trees",
            ],
            None,
        );
        git_remote(remote, &["update-ref", DEFAULT_BOARD_REF, &commit], None);

        (own_oid, foreign_oid)
    }

    #[test]
    fn rekey_keeps_only_own_blobs_but_reserves_all_remote_replica_ids() {
        let dir = TestDir::new();
        let remote = init_remote(dir.path(), "origin", ObjectFormat::Sha1);
        let checkout = init_sha1_checkout(dir.path());
        let home = dir.path().join("home");
        let init = init_board(
            detached_settings(&home, &checkout, None),
            default_init_req(&remote, &checkout),
        )
        .unwrap();

        let own = init.binding.replica;
        let id = u32::from_str_radix(own.as_str(), 16).unwrap();
        let empty_rep = ReplicaId::from_u32(id ^ 1);
        let foreign = ReplicaId::from_u32(id ^ 2);
        let (own_oid, foreign_oid) = publish_segments(&remote, own, empty_rep, foreign);

        let tlock = init.store.lock_transport(Deadline::Never, None).unwrap();
        let fetched =
            fetch_remote_for_rekey(&Git, &init.store, &tlock, tlock.binding(), ForceMode::Safe)
                .unwrap();
        assert_eq!(
            fetched.remote_replicas,
            BTreeSet::from([empty_rep, own, foreign])
        );
        assert_eq!(fetched.remote_old.len(), 1);
        assert_eq!(fetched.remote_old[0].bytes, b"{}\n");

        // A bad foreign blob is first needed by merge. It must still get one cache rebuild.
        let cache = init.store.sync_git_dir();
        unpack_objects(&cache);
        replace_loose_object(&cache, &foreign_oid, &own_oid);
        fetch_remote_for_rekey(&Git, &init.store, &tlock, tlock.binding(), ForceMode::Safe)
            .unwrap();
        drop(tlock);
        let failing = BoardStore::open(
            detached_settings(&home, &checkout, Some("dir-flush:000001.jsonl=errno(EIO)")),
            init.store.dir_name(),
            &init.binding.generation,
        )
        .unwrap();
        let err =
            super::super::rekey_board(&failing, ForceMode::Safe, Deadline::Never).unwrap_err();
        assert!(err.to_string().contains(foreign.as_str()), "{err}");
        assert_eq!(
            init.store.lock_ws(Deadline::Never, None).unwrap().binding(),
            &init.binding
        );
        let foreign_dir = init.store.workspace().events_dir.join(foreign.as_str());
        assert_eq!(
            std::fs::read(foreign_dir.join("000001.jsonl")).unwrap(),
            b"{}\n"
        );
        assert!(!foreign_dir.join("000002.jsonl").exists());

        let result =
            super::super::rekey_board(&init.store, ForceMode::Safe, Deadline::Never).unwrap();
        assert!(result.rebuilt.is_some());
        assert_eq!(
            std::fs::read(foreign_dir.join("000002.jsonl")).unwrap(),
            b"{\"foreign\":true}\n"
        );
    }
}
