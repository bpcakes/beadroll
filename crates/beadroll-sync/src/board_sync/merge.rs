use std::collections::BTreeMap;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_core::text::newlines;
use beadroll_git::{IoError, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardTail, FileMode, PublishedPin, PublishedState, SegmentDigest, Unflushed,
    check_journal_destinations, complete_board_prefix, extend_segment, flush_parent, read,
    relative, repair_board_tail, segment_files, write_atomic, write_atomic_unflushed,
};

use crate::error::Error;
use crate::link::{BlobUse, Link, MergeProgress};

const OWN_BOARD_FORK: &str = "this machine's board journal differs from the published one: \
                              run `bead board rekey` to mint a fresh store replica identity.";

#[derive(Default)]
pub(super) struct BoardMergeAcc {
    pub(super) pulled: i64,
    pub(super) progress: MergeProgress,
    pub(super) forks: Vec<String>,
}

pub(super) struct BoardMergeResult {
    pub(super) published_state: PublishedState,
    pub(super) remote_lines: BTreeMap<String, usize>,
}

struct MergeWork<'a> {
    acc: &'a mut BoardMergeAcc,
    unflushed: Unflushed,
    remote_lines: BTreeMap<String, usize>,
    published_segments: BTreeMap<String, SegmentDigest>,
    local_by_replica: BTreeMap<ReplicaId, BTreeMap<String, String>>,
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
    let first = target.with_file_name(format!("{name}.fork-{stamp_ns}"));
    if path_absent(&first)? {
        return Ok(first);
    }
    for seq in 1u32..=1024 {
        let candidate = target.with_file_name(format!("{name}.fork-{stamp_ns}-{seq}"));
        if path_absent(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(IoError::at(
        &io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted fork archive filename suffixes",
        ),
        &first,
    )
    .into())
}

fn has_higher_segment(map: &BTreeMap<String, String>, file: &str) -> bool {
    map.range::<str, _>((Bound::Excluded(file), Bound::Unbounded))
        .next()
        .is_some()
}

fn classify_replica_filename_relation(
    tip: &Oid,
    replica: ReplicaId,
    local_files: &BTreeMap<String, String>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
) -> Result<Option<String>, Error> {
    let mut l_iter = local_files.keys().peekable();
    let mut r_iter = remote_segments.keys().peekable();
    let mut interval_local_first: Option<&str> = None;
    let mut interval_has_remote = false;
    let mut first_missing_lower: Option<&str> = None;
    let mut first_divergent: Option<&str> = None;

    loop {
        match (l_iter.peek().copied(), r_iter.peek().copied()) {
            (Some(l), Some(r)) => match l.cmp(r) {
                std::cmp::Ordering::Equal => {
                    if let Some(local_first) = interval_local_first {
                        first_missing_lower.get_or_insert(local_first);
                    }
                    interval_local_first = None;
                    interval_has_remote = false;
                    l_iter.next();
                    r_iter.next();
                }
                std::cmp::Ordering::Less => {
                    interval_local_first.get_or_insert(l.as_str());
                    l_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    interval_has_remote = true;
                    r_iter.next();
                }
            },
            (Some(l), None) => {
                interval_local_first.get_or_insert(l.as_str());
                l_iter.next();
            }
            (None, Some(_)) => {
                interval_has_remote = true;
                r_iter.next();
            }
            (None, None) => break,
        }
    }
    if let Some(local_first) = interval_local_first
        && interval_has_remote
    {
        first_divergent.get_or_insert(local_first);
    }
    if let Some(missing_local) = first_missing_lower {
        return Err(Error::RemoteDamaged(format!(
            "board tree at {tip} for replica {replica} is missing lower segment \
             {missing_local} while containing higher segments"
        )));
    }
    Ok(first_divergent.map(str::to_owned))
}

fn archive_foreign_from(
    link: &Link<'_>,
    replica: ReplicaId,
    lower: Bound<&str>,
    local: &BTreeMap<String, (Oid, u64)>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let ws = link.workspace();
    let Some(files) = work.local_by_replica.get_mut(&replica) else {
        return Ok(());
    };
    let higher: Vec<(String, String)> = files
        .range::<str, _>((lower, Bound::Unbounded))
        .filter(|(file, rel)| {
            !remote_segments.get(*file).is_some_and(|(_, remote_oid)| {
                local
                    .get(*rel)
                    .is_some_and(|(local_oid, _)| local_oid == *remote_oid)
            })
        })
        .map(|(file, rel)| (file.clone(), rel.clone()))
        .collect();
    if higher.is_empty() {
        return Ok(());
    }
    let stamp = ws.settings.clock.real_ns();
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
        files.remove(&file);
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
    remote_has_higher: bool,
}

fn extend_local_segment(
    link: &mut Link<'_>,
    path: &str,
    ours: &[u8],
    theirs: &[u8],
    written_oid: Option<&Oid>,
    their_lines: usize,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let ws = link.workspace();
    let target = ws.dir.join(path);
    let added = their_lines as i64 - newlines(ours) as i64;
    work.acc.progress = MergeProgress::Merged;
    match theirs.get(ours.len()..).filter(|_| !ours.is_empty()) {
        Some(more) => {
            extend_segment(&target, more)?;
            link.memo().wrote(path, &target, theirs, written_oid);
        }
        None => {
            write_atomic_unflushed(
                &target,
                theirs,
                &mut work.unflushed,
                &ws.settings.failpoints,
            )?;
            link.memo().wrote(path, &target, theirs, written_oid);
        }
    }
    work.acc.pulled += added;
    Ok(())
}

fn merge_one_segment(
    link: &mut Link<'_>,
    tip: &Oid,
    binding: &BoardBinding,
    seg: SegmentEntry<'_>,
    local: &BTreeMap<String, (Oid, u64)>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let SegmentEntry {
        path,
        file,
        replica,
        remote_oid,
        remote_has_higher,
    } = seg;
    let ws = link.workspace();
    let target = ws.dir.join(path);
    if let Some((local_oid, local_len)) = local.get(path)
        && local_oid == remote_oid
        && regular_file_present(&target)?
    {
        let lines = link.memo().lines(path, &target)?;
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
    let blob = link.blob(tip, remote_oid)?;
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
        link.memo().wrote(path, &target, &theirs, written_oid);
        work.acc.pulled += their_lines as i64;
        return Ok(());
    };
    if theirs == ours {
        return Ok(());
    }
    let local_has_higher = work
        .local_by_replica
        .get(&replica)
        .is_some_and(|files| has_higher_segment(files, file));
    if ours.starts_with(&theirs) && !remote_has_higher {
        return Ok(());
    }
    if theirs.starts_with(&ours) && !local_has_higher {
        return extend_local_segment(link, path, &ours, &theirs, written_oid, their_lines, work);
    }
    if replica == binding.replica {
        return Err(Error::JournalFork(OWN_BOARD_FORK.to_owned()));
    }
    archive_foreign_from(
        link,
        replica,
        Bound::Excluded(file),
        local,
        remote_segments,
        work,
    )?;
    let archive = fork_archive_path(ws.settings.clock.real_ns(), &target)?;
    work.acc.progress = MergeProgress::Merged;
    write_atomic(&archive, &ours, FileMode::Private, &ws.settings.failpoints)?;
    write_atomic_unflushed(
        &target,
        &theirs,
        &mut work.unflushed,
        &ws.settings.failpoints,
    )?;
    link.memo().wrote(path, &target, &theirs, written_oid);
    work.acc.forks.push(path.to_owned());
    Ok(())
}

type RemoteReplicaMap<'a> = BTreeMap<ReplicaId, BTreeMap<String, (&'a str, &'a Oid)>>;

fn collect_remote_segments<'a>(
    tip: &Oid,
    listing: &'a [TreeEntry],
) -> Result<RemoteReplicaMap<'a>, Error> {
    let mut remote_by_replica: RemoteReplicaMap<'a> = BTreeMap::new();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind == JournalOrder::Sequenced
            && remote_by_replica
                .entry(parsed.replica)
                .or_default()
                .insert(parsed.file.to_owned(), (path, &entry.oid))
                .is_some()
        {
            return Err(Error::RemoteDamaged(format!(
                "duplicate canonical segment entry {path:?} in board tree at {tip}"
            )));
        }
    }
    Ok(remote_by_replica)
}

pub(super) fn merge_board_segments(
    link: &mut Link<'_>,
    tip: &Oid,
    binding: &BoardBinding,
    listing: &[TreeEntry],
    acc: &mut BoardMergeAcc,
) -> Result<BoardMergeResult, Error> {
    let ws = link.workspace();
    link.reload_memo();
    let mut local_by_replica: BTreeMap<ReplicaId, BTreeMap<String, String>> = BTreeMap::new();
    for path in segment_files(ws)? {
        ws.settings.git.check()?;
        let rel = relative(ws, &path);
        if let Some(parsed) = JournalPath::canonical(&rel)
            && parsed.kind == JournalOrder::Sequenced
        {
            match repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints) {
                Ok(BoardTail::Whole) => {}
                Ok(_) => acc.progress = MergeProgress::Merged,
                Err(err) => {
                    acc.progress = MergeProgress::Merged;
                    return Err(err.into());
                }
            }
            local_by_replica
                .entry(parsed.replica)
                .or_default()
                .insert(parsed.file.to_owned(), rel);
        }
    }
    let local = link.local_board_blobs(BlobUse::Comparison, binding.object_format)?;
    check_journal_destinations(
        ws,
        listing
            .iter()
            .filter_map(|entry| std::str::from_utf8(&entry.path).ok())
            .filter_map(JournalPath::canonical)
            .filter(|parsed| parsed.kind == JournalOrder::Sequenced),
    )?;
    let remote_by_replica = collect_remote_segments(tip, listing)?;
    let mut work = MergeWork {
        acc,
        unflushed: Unflushed::new(),
        remote_lines: BTreeMap::new(),
        published_segments: BTreeMap::new(),
        local_by_replica,
    };
    for (replica, segments) in remote_by_replica {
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
                link,
                replica,
                Bound::Included(&from_file),
                &local,
                &segments,
                &mut work,
            )?;
        }
        let mut iter = segments.iter().peekable();
        while let Some((file, &(path, remote_oid))) = iter.next() {
            let remote_has_higher = iter.peek().is_some();
            merge_one_segment(
                link,
                tip,
                binding,
                SegmentEntry {
                    path,
                    file,
                    replica,
                    remote_oid,
                    remote_has_higher,
                },
                &local,
                &segments,
                &mut work,
            )?;
        }
    }
    work.unflushed.flush(&ws.settings.failpoints)?;
    link.save_memo();

    Ok(BoardMergeResult {
        published_state: PublishedState {
            pin: PublishedPin::from_binding(binding),
            segments: work.published_segments,
        },
        remote_lines: work.remote_lines,
    })
}

pub(super) fn count_newly_pushed_lines(
    link: &mut Link<'_>,
    digests: &BTreeMap<String, SegmentDigest>,
    remote_lines: &BTreeMap<String, usize>,
) -> Result<i64, Error> {
    let ws = link.workspace();
    let mut pushed: i64 = 0;
    for path in digests.keys() {
        let target = ws.dir.join(path);
        let local_lines = link.memo().lines(path, &target)?;
        let remote = remote_lines.get(path).copied().unwrap_or(0);
        pushed += local_lines.saturating_sub(remote) as i64;
    }
    Ok(pushed)
}
