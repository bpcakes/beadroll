use std::collections::BTreeMap;
use std::time::Duration;

use beadroll_git::{Deadline, Oid};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, PublishedPin, PublishedState, SegmentDigest, UncertainPush,
};

use super::exchange::{
    BoardExchangeFailure, BoardExchangeOutcome, ExchangeAccum, ReadyPush, RoundControl,
};
use super::probe::utc_now;
use super::pull::{BoardPublication, verify_binding_unchanged};
use crate::error::Error;
use crate::link::Link;

const STEP4_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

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
    if let Err(err) = link.keep_published_board(&ready.commit_oid) {
        acc.warnings.push(format!(
            "push was accepted by remote, but updating local refs/beads/remote failed: {err}"
        ));
    }
    if let Err(err) = acknowledge_push_ok(store, binding, &ready.commit_published) {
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

pub(super) fn acknowledge_push_ok(
    store: &BoardStore,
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
