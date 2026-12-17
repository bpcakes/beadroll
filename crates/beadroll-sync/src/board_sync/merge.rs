use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_core::text::newlines;
use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, FileMode, PublishedPin, PublishedState, SegmentDigest, Unflushed,
    check_journal_destinations, complete_board_prefix, extend_segment, read, relative,
    repair_board_tail, segment_files, write_atomic, write_atomic_unflushed,
};

use crate::error::Error;
use crate::link::{BlobUse, Link, MergeProgress};

const OWN_BOARD_FORK: &str = "this machine's board journal differs from the published one: \
                              run `bead board rekey` to mint a fresh store replica identity.";

pub(super) struct BoardMergeResult {
    pub(super) pulled: i64,
    pub(super) progress: MergeProgress,
    pub(super) forks: Vec<String>,
    pub(super) published_state: PublishedState,
    pub(super) remote_lines: BTreeMap<String, usize>,
}

struct MergeAccum {
    pulled: i64,
    wrote: bool,
    forks: Vec<String>,
    unflushed: Unflushed,
    remote_lines: BTreeMap<String, usize>,
    published_segments: BTreeMap<String, SegmentDigest>,
}

fn fork_archive_path(stamp_ns: i128, target: &Path) -> PathBuf {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let first = target.with_file_name(format!("{name}.fork-{stamp_ns}"));
    if !first.exists() {
        return first;
    }
    for seq in 1u32..=1024 {
        let candidate = target.with_file_name(format!("{name}.fork-{stamp_ns}-{seq}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

struct SegmentEntry<'a> {
    path: &'a str,
    replica: ReplicaId,
    remote_oid: &'a Oid,
}

fn merge_one_segment(
    link: &mut Link<'_>,
    tip: &Oid,
    binding: &BoardBinding,
    seg: SegmentEntry<'_>,
    local: &BTreeMap<String, (Oid, u64)>,
    acc: &mut MergeAccum,
) -> Result<(), Error> {
    let SegmentEntry {
        path,
        replica,
        remote_oid,
    } = seg;
    let ws = link.workspace();
    let target = ws.dir.join(path);
    if let Some((local_oid, local_len)) = local.get(path)
        && local_oid == remote_oid
    {
        let lines = link.memo().lines(path, &target)?;
        acc.remote_lines.insert(path.to_owned(), lines);
        acc.published_segments.insert(
            path.to_owned(),
            SegmentDigest {
                len: *local_len,
                oid: remote_oid.clone(),
            },
        );
        return Ok(());
    }
    let ours = if target.exists() {
        read(&target)?
    } else {
        Vec::new()
    };
    let blob = link.blob(tip, remote_oid)?;
    acc.published_segments.insert(
        path.to_owned(),
        SegmentDigest {
            len: blob.len() as u64,
            oid: remote_oid.clone(),
        },
    );
    let theirs = complete_board_prefix(&blob);
    let written_oid = (theirs == blob).then_some(remote_oid);
    let their_lines = newlines(&theirs);
    acc.remote_lines.insert(path.to_owned(), their_lines);
    if theirs == ours || ours.starts_with(&theirs) {
        return Ok(());
    }
    if theirs.starts_with(&ours) {
        acc.pulled += their_lines as i64 - newlines(&ours) as i64;
        match theirs.get(ours.len()..).filter(|_| !ours.is_empty()) {
            Some(more) => {
                extend_segment(&target, more)?;
                link.memo().wrote(path, &target, &theirs, written_oid);
            }
            None => {
                write_atomic_unflushed(
                    &target,
                    &theirs,
                    &mut acc.unflushed,
                    &ws.settings.failpoints,
                )?;
                link.memo().wrote(path, &target, &theirs, written_oid);
            }
        }
        acc.wrote = true;
        return Ok(());
    }
    if replica == binding.replica {
        return Err(Error::JournalFork(OWN_BOARD_FORK.to_owned()));
    }
    let archive = fork_archive_path(ws.settings.clock.real_ns(), &target);
    write_atomic(&archive, &ours, FileMode::Private, &ws.settings.failpoints)?;
    write_atomic_unflushed(
        &target,
        &theirs,
        &mut acc.unflushed,
        &ws.settings.failpoints,
    )?;
    link.memo().wrote(path, &target, &theirs, written_oid);
    acc.wrote = true;
    acc.forks.push(path.to_owned());
    Ok(())
}

pub(super) fn merge_board_segments(
    link: &mut Link<'_>,
    tip: &Oid,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> Result<BoardMergeResult, Error> {
    let ws = link.workspace();
    link.reload_memo();
    for path in segment_files(ws)? {
        if JournalPath::is_canonical_segment(&relative(ws, &path)) {
            repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints)?;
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
    let mut acc = MergeAccum {
        pulled: 0,
        wrote: false,
        forks: Vec::new(),
        unflushed: Unflushed::new(),
        remote_lines: BTreeMap::new(),
        published_segments: BTreeMap::new(),
    };
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind == JournalOrder::Sequenced {
            merge_one_segment(
                link,
                tip,
                binding,
                SegmentEntry {
                    path,
                    replica: parsed.replica,
                    remote_oid: &entry.oid,
                },
                &local,
                &mut acc,
            )?;
        }
    }
    acc.unflushed.flush(&ws.settings.failpoints)?;
    link.save_memo();

    let progress = if acc.wrote || acc.pulled > 0 {
        MergeProgress::Merged
    } else {
        MergeProgress::Untouched
    };
    Ok(BoardMergeResult {
        pulled: acc.pulled,
        progress,
        forks: acc.forks,
        published_state: PublishedState {
            pin: PublishedPin::from_binding(binding),
            segments: acc.published_segments,
        },
        remote_lines: acc.remote_lines,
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
