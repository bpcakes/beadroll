use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardWsLock, PublishedPin, PublishedState, SegmentDigest,
};

use super::merge::BoardMergeAcc;
use super::protocol::SeedStanding;
use super::pull::{BoardPublication, verify_binding_unchanged};
use crate::error::Error;
use crate::link::{BoardFetchDirtyState, Link, MergeProgress};

/// How long a push the remote has answered waits for ws.lock to record the answer, or a created
/// board to install itself, after an interruption.
pub(super) const CLEANUP_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct BoardExchangeOutcome<S> {
    pub publication: BoardPublication,
    pub tip: Oid,
    pub pulled: i64,
    pub pushed: i64,
    pub attempts: u32,
    pub progress: MergeProgress,
    pub forks: Vec<String>,
    pub repacked: bool,
    pub rebuilt: Option<String>,
    pub binding: BoardBinding,
    pub warnings: Vec<String>,
    pub state: S,
}

#[derive(Debug)]
pub struct BoardExchangeFailure {
    pub error: Error,
    pub publication: BoardPublication,
    pub pulled: i64,
    pub progress: MergeProgress,
    pub forks: Vec<String>,
    pub rebuilt: Option<String>,
    pub binding: Option<BoardBinding>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub(super) struct ExchangeAccum {
    pub(super) merge: BoardMergeAcc,
    pub(super) binding: Option<BoardBinding>,
    pub(super) warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TipChange {
    Same,
    Advanced,
    Pushed(i64),
}

impl ExchangeAccum {
    pub(super) fn fail(
        self,
        error: Error,
        publication: BoardPublication,
        rebuilt: Option<String>,
    ) -> Box<BoardExchangeFailure> {
        Box::new(BoardExchangeFailure {
            error,
            publication,
            pulled: self.merge.pulled,
            progress: self.merge.progress,
            forks: self.merge.forks,
            rebuilt,
            binding: self.binding,
            warnings: self.warnings,
        })
    }

    fn maintain(&mut self, link: &mut Link<'_>, change: TipChange) -> Result<bool, Error> {
        link.env().check()?;
        let changed = self.merge.progress == MergeProgress::Merged || change != TipChange::Same;
        let repacked = if changed {
            match link.maintain_board() {
                Ok(repacked) => repacked,
                Err(err) if err.interrupted() => return Err(err),
                Err(err) => {
                    let prefix = match change {
                        TipChange::Pushed(_) => "push was accepted by remote, but ",
                        _ => "",
                    };
                    self.warnings
                        .push(format!("{prefix}local sync.git maintenance failed: {err}"));
                    false
                }
            }
        } else {
            false
        };
        link.env().check()?;
        Ok(repacked)
    }

    pub(super) fn finish<S>(
        mut self,
        link: &mut Link<'_>,
        attempts: u32,
        change: TipChange,
        state: S,
        (tip, binding): (Oid, BoardBinding),
    ) -> Result<BoardExchangeOutcome<S>, Box<BoardExchangeFailure>> {
        let repacked = match self.maintain(link, change) {
            Ok(repacked) => repacked,
            Err(err) => {
                return Err(self.fail(err, BoardPublication::Confirmed, link.rebuilt.clone()));
            }
        };
        Ok(BoardExchangeOutcome {
            publication: BoardPublication::Confirmed,
            tip,
            pulled: self.merge.pulled,
            pushed: match change {
                TipChange::Pushed(count) => count,
                _ => 0,
            },
            attempts,
            progress: self.merge.progress,
            forks: self.merge.forks,
            repacked,
            rebuilt: link.rebuilt.clone(),
            binding,
            warnings: self.warnings,
            state,
        })
    }
}

pub(super) fn build_published_state(
    binding: &BoardBinding,
    segments: BTreeMap<String, SegmentDigest>,
) -> PublishedState {
    PublishedState {
        pin: PublishedPin::from_binding(binding),
        segments,
    }
}

fn listing_sequenced_oids(listing: &[TreeEntry]) -> BTreeMap<&str, &Oid> {
    listing
        .iter()
        .filter_map(|entry| {
            let path = std::str::from_utf8(&entry.path).ok()?;
            let parsed = JournalPath::canonical(path)?;
            (parsed.kind == JournalOrder::Sequenced).then_some((path, &entry.oid))
        })
        .collect()
}

pub(super) fn seed_standing(
    store_dir: &Path,
    link: &Link<'_>,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> Result<SeedStanding, Error> {
    if let Some(lock) = link.board_transport_lock()
        && lock.is_publication_dirty()?
    {
        return Ok(SeedStanding::Contradicted);
    }
    match BoardMeta::read(store_dir) {
        Ok(meta) => Ok(standing_against(&meta, binding, listing)),
        Err(beadroll_store::Error::Config(_)) => Ok(SeedStanding::Contradicted),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn standing_against(
    meta: &BoardMeta,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> SeedStanding {
    let Some(published) = &meta.published_state else {
        return SeedStanding::Consistent;
    };
    let remote_oids = listing_sequenced_oids(listing);
    let listed = published.matches_binding(binding)
        && (published.segments.iter())
            .all(|(path, digest)| remote_oids.get(path.as_str()) == Some(&&digest.oid));
    if listed {
        SeedStanding::Consistent
    } else {
        SeedStanding::Contradicted
    }
}

pub(crate) fn prune_contradicted_published_state(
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
    if prune_unlisted(&mut meta, binding, listing) == Pruning::Changed {
        ws_lock.write_meta(&meta)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pruning {
    Unchanged,
    Changed,
}

pub(super) fn prune_unlisted(
    meta: &mut BoardMeta,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> Pruning {
    let Some(published) = meta.published_state.as_mut() else {
        return Pruning::Unchanged;
    };
    if !published.matches_binding(binding) {
        meta.published_state = None;
        return Pruning::Changed;
    }
    let remote_oids = listing_sequenced_oids(listing);
    let before = published.segments.len();
    published
        .segments
        .retain(|path, digest| remote_oids.get(path.as_str()) == Some(&&digest.oid));
    if published.segments.len() == before {
        Pruning::Unchanged
    } else {
        Pruning::Changed
    }
}

fn should_invalidate_published_state(err: &Error) -> bool {
    matches!(
        err,
        Error::ManifestMissing(_)
            | Error::WorkspaceMismatch { .. }
            | Error::FormatUnsupported(_)
            | Error::RemoteDamaged(_)
    )
}

/// Drops the published digests when the fetch shows the bound board gone, or when it could not
/// be marked dirty beforehand.
pub(super) fn invalidate_after_failed_fetch(
    store: &BoardStore,
    link: &mut Link<'_>,
    binding: &BoardBinding,
    error: Error,
) -> Error {
    let format_mismatch = link.take_board_format_mismatch();
    let dirty = link.take_board_fetch_dirty();
    if format_mismatch
        || dirty == BoardFetchDirtyState::MarkFailed
        || should_invalidate_published_state(&error)
    {
        return invalidate_published_state_or_annotate(store, link, binding, dirty, error);
    }
    error
}

fn invalidate_published_state_or_annotate(
    store: &BoardStore,
    link: &Link<'_>,
    binding: &BoardBinding,
    dirty: BoardFetchDirtyState,
    primary: Error,
) -> Error {
    let dirty_marked = match dirty {
        BoardFetchDirtyState::Marked => true,
        BoardFetchDirtyState::MarkFailed => false,
        BoardFetchDirtyState::Untouched => match link.board_transport_lock() {
            Some(lock) => lock.mark_publication_dirty().is_ok(),
            None => true,
        },
    };
    let cleared = invalidate_published_state(store, binding).is_ok();
    if cleared {
        if dirty_marked && let Some(lock) = link.board_transport_lock() {
            let _ = lock.clear_publication_dirty();
        }
        return primary;
    }
    if dirty_marked {
        return primary;
    }
    Error::WithHint {
        source: Box::new(primary),
        hint: format!(
            "local publication state could not be invalidated; run `{}` \
               successfully before `bead board leave --forget` (forced deletion may lose \
               unpublished data)",
            link.board_sync_command()
        ),
    }
}

fn invalidate_published_state(store: &BoardStore, binding: &BoardBinding) -> Result<(), Error> {
    let cleanup_deadline =
        Deadline::after(CLEANUP_LOCK_TIMEOUT).min(store.workspace().settings.git.deadline());
    let ws_lock = store.lock_ws(cleanup_deadline, None)?;
    verify_binding_unchanged(ws_lock.binding(), binding)?;
    let last_sync = BoardMeta::read(store.dir()).ok().and_then(|m| m.last_sync);
    let meta = BoardMeta {
        last_sync,
        published_state: Some(PublishedState::empty_for(ws_lock.binding())),
    };
    ws_lock.write_meta(&meta)?;
    Ok(())
}
