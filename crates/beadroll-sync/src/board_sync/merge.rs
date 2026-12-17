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
    BoardBinding, BoardMeta, BoardTail, BoardWsLock, FileMode, PublishedPin, PublishedState,
    SegmentDigest, Unflushed, check_journal_destinations, complete_board_prefix, extend_segment,
    flush_parent, read, relative, repair_board_tail, segment_files, write_atomic,
    write_atomic_unflushed,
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

fn fork_archive_path(stamp_ns: i128, target: &Path) -> Result<PathBuf, Error> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let first = target.with_file_name(format!("{name}.fork-{stamp_ns}"));
    if !first.exists() {
        return Ok(first);
    }
    for seq in 1u32..=1024 {
        let candidate = target.with_file_name(format!("{name}.fork-{stamp_ns}-{seq}"));
        if !candidate.exists() {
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

pub(super) fn prune_contradicted_published_state(
    store_dir: &Path,
    ws_lock: &BoardWsLock<'_>,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> Result<(), Error> {
    let mut meta = match BoardMeta::read(store_dir) {
        Ok(meta) => meta,
        Err(beadroll_store::Error::Config(_)) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let Some(published) = meta.published_state.as_mut() else {
        return Ok(());
    };
    if published.pin != PublishedPin::from_binding(binding) {
        meta.published_state = None;
        ws_lock.write_meta(&meta)?;
        return Ok(());
    }
    let remote_oids: BTreeMap<&str, &Oid> = listing
        .iter()
        .filter_map(|entry| {
            let path = std::str::from_utf8(&entry.path).ok()?;
            let parsed = JournalPath::canonical(path)?;
            (parsed.kind == JournalOrder::Sequenced).then_some((path, &entry.oid))
        })
        .collect();
    let before = published.segments.len();
    published
        .segments
        .retain(|path, digest| remote_oids.get(path.as_str()) == Some(&&digest.oid));
    if published.segments.len() != before {
        ws_lock.write_meta(&meta)?;
    }
    Ok(())
}

fn classify_replica_filename_relation(
    tip: &Oid,
    replica: ReplicaId,
    local_files: &BTreeMap<String, String>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
) -> Result<Option<String>, Error> {
    let local_only: Vec<&String> = local_files
        .keys()
        .filter(|file| !remote_segments.contains_key(*file))
        .collect();
    let remote_only: Vec<&String> = remote_segments
        .keys()
        .filter(|file| !local_files.contains_key(*file))
        .collect();
    if local_only.is_empty() {
        return Ok(None);
    }
    let has_shared_between = |a: &str, b: &str| {
        let (lo, hi) = if a < b { (a, b) } else { (b, a) };
        local_files
            .range::<str, _>((Bound::Excluded(lo), Bound::Excluded(hi)))
            .any(|(shared, _)| remote_segments.contains_key(shared))
    };
    if !remote_only.is_empty()
        && let Some(from_file) = local_only.iter().copied().find(|local_file| {
            remote_only
                .iter()
                .copied()
                .any(|remote_file| !has_shared_between(local_file, remote_file))
        })
    {
        return Ok(Some(from_file.clone()));
    }
    if let Some(missing_local) = local_only.iter().copied().find(|local_file| {
        remote_segments
            .range::<str, _>((Bound::Excluded(local_file.as_str()), Bound::Unbounded))
            .any(|(remote_file, _)| local_files.contains_key(remote_file))
    }) {
        return Err(Error::RemoteDamaged(format!(
            "board tree at {tip} for replica {replica} is missing lower segment \
             {missing_local} while containing higher segments"
        )));
    }
    Ok(None)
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
        if path.exists() {
            let bytes = read(&path)?;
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
        && target.exists()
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
    let ours_opt = if target.exists() {
        Some(read(&target)?)
    } else {
        None
    };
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
