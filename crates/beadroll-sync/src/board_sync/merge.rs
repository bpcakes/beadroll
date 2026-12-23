mod foreign;
mod preflight;

use std::collections::BTreeMap;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::text::newlines;
use beadroll_git::{IoError, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardTail, FileMode, Memo, PublishedPin, PublishedState, SegmentDigest,
    Unflushed, Workspace, bounded_board_archive_base, complete_board_prefix, extend_segment,
    flush_parent, read, repair_board_tail, write_atomic, write_atomic_unflushed,
};

pub(crate) use preflight::preflight_board_merge;

use super::local::{LocalSegments, local_segments};
use super::remote::BoardRemote;
use crate::error::Error;
use crate::link::MergeProgress;
use preflight::{
    LocalReplicaMap, classify_replica_filename_relation, collect_local_segments,
    collect_remote_segments,
};

const OWN_BOARD_FORK: &str = "this machine's board journal differs from the published one: \
                              run `bead board rekey` to mint a fresh store replica identity.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoardMergeScope {
    AllReplicas,
    ForeignOnly(ReplicaId),
}

impl BoardMergeScope {
    fn includes(self, replica: ReplicaId) -> bool {
        match self {
            Self::AllReplicas => true,
            Self::ForeignOnly(excluded) => replica != excluded,
        }
    }
}

#[derive(Default)]
pub(crate) struct BoardMergeAcc {
    pub(crate) pulled: i64,
    pub(crate) progress: MergeProgress,
    pub(crate) forks: Vec<String>,
}

pub(crate) struct BoardMergeResult {
    pub(crate) published_state: PublishedState,
    pub(super) remote_lines: BTreeMap<String, usize>,
}

/// Which version is merged into which store.
#[derive(Clone, Copy)]
struct Merging<'a> {
    ws: &'a Workspace,
    tip: &'a Oid,
    own: ReplicaId,
    scope: BoardMergeScope,
}

struct MergeWork<'a> {
    at: Merging<'a>,
    acc: &'a mut BoardMergeAcc,
    unflushed: Unflushed,
    remote_lines: BTreeMap<String, usize>,
    published_segments: BTreeMap<String, SegmentDigest>,
    local_by_replica: LocalReplicaMap,
    merge_fork_stamp: Option<i128>,
}

impl MergeWork<'_> {
    fn merge_fork_stamp(&mut self) -> i128 {
        let clock = &self.at.ws.settings.clock;
        *self.merge_fork_stamp.get_or_insert_with(|| clock.real_ns())
    }
}

pub(super) fn path_absent(path: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(IoError::at(&err, path).into()),
    }
}

pub(super) fn regular_file_present(path: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "segment path is not a regular file",
            ),
            path,
        )
        .into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(IoError::at(&err, path).into()),
    }
}

pub(super) fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    if !regular_file_present(path)? {
        return Ok(None);
    }
    Ok(Some(read(path)?))
}

fn fork_archive_path(stamp_ns: i128, target: &Path) -> Result<PathBuf, Error> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let stamp_text = stamp_ns.to_string();
    let base = bounded_board_archive_base(&name, &stamp_text, "");
    let candidate = target.with_file_name(&base);
    if path_absent(&candidate)? {
        return Ok(candidate);
    }
    for seq in 1u32..=1024 {
        let numbered = target.with_file_name(format!("{base}-{seq}"));
        if path_absent(&numbered)? {
            return Ok(numbered);
        }
    }
    Err(IoError::at(
        &io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted fork archive filename suffixes",
        ),
        &candidate,
    )
    .into())
}

fn has_higher_segment<T>(map: &BTreeMap<String, T>, file: &str) -> bool {
    map.range::<str, _>((Bound::Excluded(file), Bound::Unbounded))
        .next()
        .is_some()
}

fn archive_foreign_from(
    replica: ReplicaId,
    lower: Bound<&str>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
    local_blobs: &LocalSegments,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let ws = work.at.ws;
    let Some(files) = work.local_by_replica.get(&replica) else {
        return Ok(());
    };
    let higher: Vec<(String, String)> = files
        .range::<str, _>((lower, Bound::Unbounded))
        .filter(|(file, rel)| {
            !matches!(
                (remote_segments.get(*file), local_blobs.get(*rel)),
                (Some(&(_, remote_oid)), Some((local_oid, _))) if local_oid == remote_oid
            )
        })
        .map(|(file, rel)| (file.clone(), rel.clone()))
        .collect();
    if higher.is_empty() {
        return Ok(());
    }
    let stamp = work.merge_fork_stamp();
    // Archive and remove higher-numbered local segments in descending order BEFORE replacing
    // earlier divergent files so an interrupted fork merge stays restart-safe.
    let mut last_removed: Option<PathBuf> = None;
    for (file, rel) in higher.into_iter().rev() {
        let path = ws.dir.join(&rel);
        if let Some(bytes) = read_if_present(&path)? {
            let archive = fork_archive_path(stamp, &path)?;
            work.acc.progress = MergeProgress::Merged;
            write_atomic(&archive, &bytes, FileMode::Private, &ws.settings.failpoints)?;
            std::fs::remove_file(&path).map_err(|err| IoError::at(&err, &path))?;
            last_removed = Some(path);
            work.acc.forks.push(rel);
        }
        if let Some(files) = work.local_by_replica.get_mut(&replica) {
            files.remove(&file);
        }
    }
    if let Some(removed_path) = last_removed {
        flush_parent(&removed_path, &ws.settings.failpoints)?;
    }
    Ok(())
}

struct SegmentEntry<'a> {
    path: &'a str,
    file: &'a str,
    replica: ReplicaId,
    remote_oid: &'a Oid,
}

enum SegmentChange {
    Keep,
    Extend,
    Replace,
}

fn segment_change(
    file: &str,
    local_files: Option<&BTreeMap<String, String>>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
    ours: &[u8],
    theirs: &[u8],
) -> SegmentChange {
    if ours == theirs || (ours.starts_with(theirs) && !has_higher_segment(remote_segments, file)) {
        SegmentChange::Keep
    } else if theirs.starts_with(ours)
        && local_files.is_none_or(|files| !has_higher_segment(files, file))
    {
        SegmentChange::Extend
    } else {
        SegmentChange::Replace
    }
}

fn extend_local_segment(
    memo: &mut Memo,
    path: &str,
    ours: &[u8],
    theirs: &[u8],
    written_oid: Option<&Oid>,
    their_lines: usize,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let ws = work.at.ws;
    let target = ws.dir.join(path);
    let added = their_lines as i64 - newlines(ours) as i64;
    work.acc.progress = MergeProgress::Merged;
    match theirs.get(ours.len()..).filter(|_| !ours.is_empty()) {
        Some(more) => {
            extend_segment(&target, more)?;
            memo.wrote(path, &target, theirs, written_oid);
        }
        None => {
            write_atomic_unflushed(
                &target,
                theirs,
                &mut work.unflushed,
                &ws.settings.failpoints,
            )?;
            memo.wrote(path, &target, theirs, written_oid);
        }
    }
    work.acc.pulled += added;
    Ok(())
}

fn merge_one_segment(
    remote: &mut dyn BoardRemote,
    seg: SegmentEntry<'_>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
    local: &LocalSegments,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let SegmentEntry {
        path,
        file,
        replica,
        remote_oid,
    } = seg;
    let Merging { ws, tip, own, .. } = work.at;
    let target = ws.dir.join(path);
    if let Some((local_oid, local_len)) = local.get(path)
        && local_oid == remote_oid
        && regular_file_present(&target)?
    {
        let lines = remote.memo().lines(path, &target)?;
        work.remote_lines.insert(path.to_owned(), lines);
        work.published_segments.insert(
            path.to_owned(),
            SegmentDigest {
                len: *local_len,
                oid: remote_oid.clone(),
            },
        );
        return Ok(());
    }
    let ours_opt = read_if_present(&target)?;
    let blob = remote.segment(tip, remote_oid)?;
    work.published_segments.insert(
        path.to_owned(),
        SegmentDigest {
            len: blob.len() as u64,
            oid: remote_oid.clone(),
        },
    );
    let theirs = complete_board_prefix(&blob);
    let written_oid = (theirs == blob).then_some(remote_oid);
    let their_lines = newlines(&theirs);
    work.remote_lines.insert(path.to_owned(), their_lines);

    let Some(ours) = ours_opt else {
        work.acc.progress = MergeProgress::Merged;
        write_atomic_unflushed(
            &target,
            &theirs,
            &mut work.unflushed,
            &ws.settings.failpoints,
        )?;
        remote.memo().wrote(path, &target, &theirs, written_oid);
        work.acc.pulled += their_lines as i64;
        return Ok(());
    };
    match segment_change(
        file,
        work.local_by_replica.get(&replica),
        remote_segments,
        &ours,
        &theirs,
    ) {
        SegmentChange::Keep => return Ok(()),
        SegmentChange::Extend => {
            return extend_local_segment(
                remote.memo(),
                path,
                &ours,
                &theirs,
                written_oid,
                their_lines,
                work,
            );
        }
        SegmentChange::Replace => {}
    }
    if replica == own {
        return Err(Error::JournalFork(OWN_BOARD_FORK.to_owned()));
    }
    archive_foreign_from(replica, Bound::Excluded(file), remote_segments, local, work)?;
    let stamp = work.merge_fork_stamp();
    let archive = fork_archive_path(stamp, &target)?;
    work.acc.progress = MergeProgress::Merged;
    write_atomic(&archive, &ours, FileMode::Private, &ws.settings.failpoints)?;
    write_atomic_unflushed(
        &target,
        &theirs,
        &mut work.unflushed,
        &ws.settings.failpoints,
    )?;
    remote.memo().wrote(path, &target, &theirs, written_oid);
    work.acc.forks.push(path.to_owned());
    Ok(())
}

pub(crate) fn merge_board_segments(
    remote: &mut dyn BoardRemote,
    ws: &Workspace,
    tip: &Oid,
    binding: &BoardBinding,
    listing: &[TreeEntry],
    scope: BoardMergeScope,
    acc: &mut BoardMergeAcc,
) -> Result<BoardMergeResult, Error> {
    let at = Merging {
        ws,
        tip,
        own: binding.replica,
        scope,
    };
    remote.reload_memo();
    let events = beadroll_store::pin_board_events(ws)?;
    let local_by_replica = collect_local_segments(ws, &events, |path, replica, _| {
        if !scope.includes(replica) {
            return Ok(false);
        }
        let result = repair_board_tail(path, &ws.settings.clock, &ws.settings.failpoints);
        if !matches!(result, Ok(BoardTail::Whole)) {
            acc.progress = MergeProgress::Merged;
        }
        result?;
        Ok(true)
    })?;
    let local = local_segments(ws, remote.memo(), binding.object_format)?;
    let remote_by_replica = collect_remote_segments(ws, tip, listing, scope)?;
    foreign::check_foreign_history(remote, at, &remote_by_replica, &local, &events)?;
    drop(events);
    let mut work = MergeWork {
        at,
        acc,
        unflushed: Unflushed::new(),
        remote_lines: BTreeMap::new(),
        published_segments: BTreeMap::new(),
        local_by_replica,
        merge_fork_stamp: None,
    };
    let merged = remote_by_replica
        .into_iter()
        .try_for_each(|(replica, segments)| {
            if !scope.includes(replica) {
                return Ok(());
            }
            ws.settings.git.check()?;
            let divergent_file = match work.local_by_replica.get(&replica) {
                Some(local_files) => {
                    classify_replica_filename_relation(tip, replica, local_files, &segments)?
                }
                None => None,
            };
            if let Some(from_file) = divergent_file {
                if replica == binding.replica {
                    return Err(Error::JournalFork(OWN_BOARD_FORK.to_owned()));
                }
                archive_foreign_from(
                    replica,
                    Bound::Included(&from_file),
                    &segments,
                    &local,
                    &mut work,
                )?;
            }
            for (file, &(path, remote_oid)) in &segments {
                merge_one_segment(
                    remote,
                    SegmentEntry {
                        path,
                        file,
                        replica,
                        remote_oid,
                    },
                    &segments,
                    &local,
                    &mut work,
                )?;
            }
            Ok(())
        });
    // A rebuild can retry this merge and skip the segments already installed by this attempt.
    if matches!(merged, Ok(()) | Err(Error::SyncRepoDamaged(_))) {
        work.unflushed.flush(&ws.settings.failpoints)?;
    }
    merged?;
    remote.save_memo();

    Ok(BoardMergeResult {
        published_state: PublishedState {
            pin: PublishedPin::from_binding(binding),
            segments: work.published_segments,
        },
        remote_lines: work.remote_lines,
    })
}

pub(super) fn count_newly_pushed_lines(
    ws: &Workspace,
    memo: &mut Memo,
    digests: &BTreeMap<String, SegmentDigest>,
    remote_lines: &BTreeMap<String, usize>,
) -> Result<i64, Error> {
    let mut pushed: i64 = 0;
    for path in digests.keys() {
        let target = ws.dir.join(path);
        let local_lines = memo.lines(path, &target)?;
        let remote = remote_lines.get(path).copied().unwrap_or(0);
        pushed += local_lines.saturating_sub(remote) as i64;
    }
    Ok(pushed)
}
