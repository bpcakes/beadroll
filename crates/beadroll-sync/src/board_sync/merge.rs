use std::collections::BTreeMap;
use std::io;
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
    local_by_replica: BTreeMap<ReplicaId, BTreeMap<u32, String>>,
}

fn segment_sequence(path: &str) -> Option<u32> {
    path.rsplit('/')
        .next()?
        .strip_suffix(".jsonl")?
        .parse::<u32>()
        .ok()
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

fn archive_foreign_suffix(
    link: &Link<'_>,
    replica: ReplicaId,
    from_seq: u32,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let ws = link.workspace();
    let Some(seqs) = work.local_by_replica.get_mut(&replica) else {
        return Ok(());
    };
    let higher: Vec<(u32, String)> = seqs
        .range((from_seq.saturating_add(1))..)
        .map(|(&seq, rel)| (seq, rel.clone()))
        .collect();
    if higher.is_empty() {
        return Ok(());
    }
    let stamp = ws.settings.clock.real_ns();
    // Archive and remove higher-numbered local segments in descending order BEFORE replacing
    // `from_seq` so an interrupted fork merge stays restart-safe.
    let mut parent_dir = None;
    for (seq, rel) in higher.into_iter().rev() {
        let path = ws.dir.join(&rel);
        if path.exists() {
            let bytes = read(&path)?;
            let archive = fork_archive_path(stamp, &path)?;
            write_atomic(&archive, &bytes, FileMode::Private, &ws.settings.failpoints)?;
            std::fs::remove_file(&path).map_err(|err| IoError::at(&err, &path))?;
            parent_dir = path.parent().map(Path::to_path_buf);
            work.acc.progress = MergeProgress::Merged;
            work.acc.forks.push(rel);
        }
        seqs.remove(&seq);
    }
    if let Some(dir) = parent_dir {
        flush_parent(&dir, &ws.settings.failpoints)?;
    }
    Ok(())
}

struct SegmentEntry<'a> {
    path: &'a str,
    replica: ReplicaId,
    seq: u32,
    remote_oid: &'a Oid,
}

fn merge_one_segment(
    link: &mut Link<'_>,
    tip: &Oid,
    binding: &BoardBinding,
    seg: SegmentEntry<'_>,
    local: &BTreeMap<String, (Oid, u64)>,
    work: &mut MergeWork<'_>,
) -> Result<(), Error> {
    let SegmentEntry {
        path,
        replica,
        seq,
        remote_oid,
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
        write_atomic_unflushed(
            &target,
            &theirs,
            &mut work.unflushed,
            &ws.settings.failpoints,
        )?;
        link.memo().wrote(path, &target, &theirs, written_oid);
        work.acc.pulled += their_lines as i64;
        work.acc.progress = MergeProgress::Merged;
        return Ok(());
    };
    if theirs == ours || ours.starts_with(&theirs) {
        return Ok(());
    }
    if theirs.starts_with(&ours) {
        let added = their_lines as i64 - newlines(&ours) as i64;
        match theirs.get(ours.len()..).filter(|_| !ours.is_empty()) {
            Some(more) => {
                extend_segment(&target, more)?;
                link.memo().wrote(path, &target, &theirs, written_oid);
            }
            None => {
                write_atomic_unflushed(
                    &target,
                    &theirs,
                    &mut work.unflushed,
                    &ws.settings.failpoints,
                )?;
                link.memo().wrote(path, &target, &theirs, written_oid);
            }
        }
        work.acc.pulled += added;
        work.acc.progress = MergeProgress::Merged;
        return Ok(());
    }
    if replica == binding.replica {
        return Err(Error::JournalFork(OWN_BOARD_FORK.to_owned()));
    }
    archive_foreign_suffix(link, replica, seq, work)?;
    let archive = fork_archive_path(ws.settings.clock.real_ns(), &target)?;
    write_atomic(&archive, &ours, FileMode::Private, &ws.settings.failpoints)?;
    write_atomic_unflushed(
        &target,
        &theirs,
        &mut work.unflushed,
        &ws.settings.failpoints,
    )?;
    link.memo().wrote(path, &target, &theirs, written_oid);
    work.acc.progress = MergeProgress::Merged;
    work.acc.forks.push(path.to_owned());
    Ok(())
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
    let mut local_by_replica: BTreeMap<ReplicaId, BTreeMap<u32, String>> = BTreeMap::new();
    for path in segment_files(ws)? {
        let rel = relative(ws, &path);
        if let Some(parsed) = JournalPath::canonical(&rel)
            && parsed.kind == JournalOrder::Sequenced
        {
            if repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints)?
                != BoardTail::Whole
            {
                acc.progress = MergeProgress::Merged;
            }
            if let Some(seq) = segment_sequence(&rel) {
                local_by_replica
                    .entry(parsed.replica)
                    .or_default()
                    .insert(seq, rel);
            }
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
    let mut remote_by_replica: BTreeMap<ReplicaId, BTreeMap<u32, (&str, &Oid)>> = BTreeMap::new();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind == JournalOrder::Sequenced
            && let Some(seq) = segment_sequence(path)
        {
            remote_by_replica
                .entry(parsed.replica)
                .or_default()
                .insert(seq, (path, &entry.oid));
        }
    }
    let mut work = MergeWork {
        acc,
        unflushed: Unflushed::new(),
        remote_lines: BTreeMap::new(),
        published_segments: BTreeMap::new(),
        local_by_replica,
    };
    for (replica, segments) in remote_by_replica {
        for (seq, (path, remote_oid)) in segments {
            merge_one_segment(
                link,
                tip,
                binding,
                SegmentEntry {
                    path,
                    replica,
                    seq,
                    remote_oid,
                },
                &local,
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
