use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardWsLock, PublishedPin, PublishedState, SegmentDigest,
    UncertainPush,
};

use super::merge::BoardMergeAcc;
use super::probe::utc_now;
use super::pull::{BoardPublication, verify_binding_unchanged};
use crate::error::Error;
use crate::link::{BoardFetchDirtyState, Link, MergeProgress};

const STEP4_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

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
}

pub(super) struct ReadyPush {
    pub(super) fetched_tip: Oid,
    pub(super) commit_oid: Oid,
    pub(super) commit_published: PublishedState,
    pub(super) new_uncertain: UncertainPush,
    pub(super) prior_in_flight: Option<UncertainPush>,
    pub(super) pushed: i64,
}

pub(super) enum RoundControl<S> {
    Done(Box<BoardExchangeOutcome<S>>),
    NextAttempt,
    RebuildAndRetry,
}

pub(super) struct AckCtx<'a> {
    pub(super) store: &'a BoardStore,
    pub(super) binding: &'a BoardBinding,
    pub(super) ready: &'a ReadyPush,
    pub(super) attempt: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TipChange {
    Same,
    Advanced,
}

pub(super) fn finish_unchanged<S>(
    tip: Oid,
    attempt: u32,
    binding: BoardBinding,
    round_state: Option<S>,
    link: &mut Link<'_>,
    mut acc: ExchangeAccum,
    tip_change: TipChange,
) -> Result<BoardExchangeOutcome<S>, Box<BoardExchangeFailure>> {
    let Some(state) = round_state else {
        return Err(acc.fail(
            Error::Validation("missing board validation state".to_owned()),
            BoardPublication::Unconfirmed,
            link.rebuilt.clone(),
        ));
    };
    if let Err(err) = link.env().check() {
        return Err(acc.fail(
            err.into(),
            BoardPublication::Confirmed,
            link.rebuilt.clone(),
        ));
    }
    let repacked = if acc.merge.progress == crate::link::MergeProgress::Merged
        || tip_change == TipChange::Advanced
    {
        match link.maintain_board() {
            Ok(repacked) => repacked,
            Err(err) if err.interrupted() => {
                return Err(acc.fail(err, BoardPublication::Confirmed, link.rebuilt.clone()));
            }
            Err(err) => {
                acc.warnings
                    .push(format!("local sync.git maintenance failed: {err}"));
                false
            }
        }
    } else {
        false
    };
    if let Err(err) = link.env().check() {
        return Err(acc.fail(
            err.into(),
            BoardPublication::Confirmed,
            link.rebuilt.clone(),
        ));
    }
    Ok(BoardExchangeOutcome {
        publication: BoardPublication::Confirmed,
        tip,
        pulled: acc.merge.pulled,
        pushed: 0,
        attempts: attempt,
        progress: acc.merge.progress,
        forks: acc.merge.forks,
        repacked,
        rebuilt: link.rebuilt.clone(),
        binding,
        warnings: acc.warnings,
        state,
    })
}

pub(super) fn finish_push_ok<S>(
    ctx: AckCtx<'_>,
    link: &mut Link<'_>,
    round_state: Option<S>,
    acc: &mut ExchangeAccum,
) -> Result<RoundControl<S>, Box<BoardExchangeFailure>> {
    let AckCtx {
        store,
        binding,
        ready,
        attempt,
    } = ctx;
    if link.env().check().is_ok()
        && let Err(err) = link.keep_published_board(&ready.commit_oid)
    {
        acc.warnings.push(format!(
            "push was accepted by remote, but updating local refs/beads/remote failed: {err}"
        ));
    }
    if let Err(err) = acknowledge_push_ok(store, link, binding, &ready.commit_published) {
        acc.warnings.push(format!(
            "push was accepted by remote, but updating local board metadata failed: {err}"
        ));
    }
    // `acknowledge_push_ok` has already released `ws.lock`; check interruption and run
    // `maintain_board()` solely under `transport.lock`, propagating cancellation with
    // `BoardPublication::Confirmed` just like `finish_unchanged`.
    if let Err(err) = link.env().check() {
        return Err(std::mem::take(acc).fail(
            err.into(),
            BoardPublication::Confirmed,
            link.rebuilt.clone(),
        ));
    }
    let repacked = match link.maintain_board() {
        Ok(repacked) => repacked,
        Err(err) if err.interrupted() => {
            return Err(std::mem::take(acc).fail(
                err,
                BoardPublication::Confirmed,
                link.rebuilt.clone(),
            ));
        }
        Err(err) => {
            acc.warnings.push(format!(
                "push was accepted by remote, but local sync.git maintenance failed: {err}"
            ));
            false
        }
    };
    if let Err(err) = link.env().check() {
        return Err(std::mem::take(acc).fail(
            err.into(),
            BoardPublication::Confirmed,
            link.rebuilt.clone(),
        ));
    }
    let Some(state) = round_state else {
        return Err(std::mem::take(acc).fail(
            Error::Validation("missing board validation state".to_owned()),
            BoardPublication::Confirmed,
            link.rebuilt.clone(),
        ));
    };
    let taken = std::mem::take(acc);
    Ok(RoundControl::Done(Box::new(BoardExchangeOutcome {
        publication: BoardPublication::Confirmed,
        tip: ready.commit_oid.clone(),
        pulled: taken.merge.pulled,
        pushed: ready.pushed,
        attempts: attempt,
        progress: taken.merge.progress,
        forks: taken.merge.forks,
        repacked,
        rebuilt: link.rebuilt.clone(),
        binding: binding.clone(),
        warnings: taken.warnings,
        state,
    })))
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

pub(super) fn seed_contradicts_published_state(
    store_dir: &Path,
    link: &Link<'_>,
    binding: &BoardBinding,
    listing: &[TreeEntry],
) -> Result<bool, Error> {
    if let Some(lock) = link.board_transport_lock()
        && lock.is_publication_dirty()?
    {
        return Ok(true);
    }
    let meta = match BoardMeta::read(store_dir) {
        Ok(meta) => meta,
        Err(beadroll_store::Error::Config(_)) => return Ok(true),
        Err(err) => return Err(err.into()),
    };
    let Some(published) = meta.published_state else {
        return Ok(false);
    };
    if published.pin != PublishedPin::from_binding(binding) {
        return Ok(true);
    }
    let remote_oids = listing_sequenced_oids(listing);
    Ok(published
        .segments
        .iter()
        .any(|(path, digest)| remote_oids.get(path.as_str()) != Some(&&digest.oid)))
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
    let Some(published) = meta.published_state.as_mut() else {
        return Ok(());
    };
    if published.pin != PublishedPin::from_binding(binding) {
        meta.published_state = None;
        ws_lock.write_meta(&meta)?;
        return Ok(());
    }
    let remote_oids = listing_sequenced_oids(listing);
    let before = published.segments.len();
    published
        .segments
        .retain(|path, digest| remote_oids.get(path.as_str()) == Some(&&digest.oid));
    if published.segments.len() != before {
        ws_lock.write_meta(&meta)?;
    }
    Ok(())
}

pub(super) fn should_invalidate_published_state(err: &Error) -> bool {
    matches!(
        err,
        Error::ManifestMissing(_)
            | Error::WorkspaceMismatch { .. }
            | Error::FormatUnsupported(_)
            | Error::RemoteDamaged(_)
    )
}

pub(super) fn invalidate_published_state_or_annotate(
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
        Deadline::after(STEP4_CLEANUP_TIMEOUT).min(store.workspace().settings.git.deadline());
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

pub(super) fn acknowledge_push_ok(
    store: &BoardStore,
    link: &Link<'_>,
    binding: &BoardBinding,
    commit_published: &PublishedState,
) -> Result<(), Error> {
    let cleanup_deadline = Deadline::after(STEP4_CLEANUP_TIMEOUT);
    let ws_lock = store.lock_ws(cleanup_deadline, None)?;
    verify_binding_unchanged(ws_lock.binding(), binding)?;
    ws_lock.clear_uncertain_push()?;
    let meta = BoardMeta {
        last_sync: Some(utc_now(&store.workspace().settings.clock)),
        published_state: Some(commit_published.clone()),
    };
    ws_lock.write_meta(&meta)?;
    if let Some(lock) = link.board_transport_lock() {
        let _ = lock.clear_publication_dirty();
    }
    Ok(())
}

pub(super) fn clear_push_uncertain(
    store: &BoardStore,
    binding: &BoardBinding,
    written: &UncertainPush,
    restore_prior: Option<&UncertainPush>,
) -> Result<(), Error> {
    let cleanup_deadline = Deadline::after(STEP4_CLEANUP_TIMEOUT);
    let ws_lock = store.lock_ws(cleanup_deadline, None)?;
    verify_binding_unchanged(ws_lock.binding(), binding)?;
    if let Some(current) = UncertainPush::read(store.dir())?
        && current == *written
    {
        match restore_prior {
            Some(prior) => ws_lock.write_uncertain_push(prior)?,
            None => ws_lock.clear_uncertain_push()?,
        }
    }
    Ok(())
}
