use std::path::Path;

use beadroll_git::{Cancel, Deadline, Oid};
use beadroll_store::{BoardBinding, BoardMeta, BoardStore, BoardWsLock, UncertainPush};

use super::BoardValidator;
use super::merge::merge_board_segments;
use super::probe::utc_now;
use crate::error::Error;
use crate::link::{Link, MergeProgress, SyncDirection};
use crate::synchronise::Rebuild;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardPublication {
    Confirmed,
    Unconfirmed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UncertainResolution {
    None,
    AcceptedCleared,
    DisplacedCleared,
    StillInFlight,
    StaleLeftUntouched,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeededTip {
    pub generation: String,
    pub binding_epoch: u64,
    pub endpoint: String,
    pub ssh_command: Option<String>,
    pub tip: Oid,
}

impl SeededTip {
    pub fn from_binding(binding: &BoardBinding, tip: Oid) -> Self {
        Self {
            generation: binding.generation.clone(),
            binding_epoch: binding.binding_epoch,
            endpoint: binding.endpoint.clone(),
            ssh_command: binding.ssh_command.clone(),
            tip,
        }
    }

    pub fn matches(&self, binding: &BoardBinding) -> bool {
        self.generation == binding.generation
            && self.binding_epoch == binding.binding_epoch
            && self.endpoint == binding.endpoint
            && self.ssh_command == binding.ssh_command
    }
}

#[derive(Debug)]
pub struct BoardPullOutcome<S> {
    pub tip: Oid,
    pub pulled: i64,
    pub progress: MergeProgress,
    pub forks: Vec<String>,
    pub uncertain: UncertainResolution,
    pub rebuilt: Option<String>,
    pub binding: BoardBinding,
    pub state: S,
}

pub(super) enum ReconciledUncertain {
    None,
    AcceptedClear(UncertainPush),
    DisplacedClear(UncertainPush),
    StillInFlight(UncertainPush),
    Stale,
}

impl ReconciledUncertain {
    pub(super) fn summary(&self) -> UncertainResolution {
        match self {
            Self::None => UncertainResolution::None,
            Self::AcceptedClear(_) => UncertainResolution::AcceptedCleared,
            Self::DisplacedClear(_) => UncertainResolution::DisplacedCleared,
            Self::StillInFlight(_) => UncertainResolution::StillInFlight,
            Self::Stale => UncertainResolution::StaleLeftUntouched,
        }
    }
}

pub(super) fn reconcile_uncertain_push(
    link: &mut Link<'_>,
    binding: &BoardBinding,
    tip: &Oid,
    store_dir: &Path,
) -> Result<ReconciledUncertain, Error> {
    let existing = match UncertainPush::read(store_dir) {
        Ok(Some(up)) => up,
        Ok(None) => return Ok(ReconciledUncertain::None),
        Err(beadroll_store::Error::Config(_)) => return Ok(ReconciledUncertain::Stale),
        Err(err) => return Err(err.into()),
    };
    if existing.binding_epoch != binding.binding_epoch
        || existing.endpoint != binding.endpoint
        || !existing.commit_published.matches_binding(binding)
    {
        return Ok(ReconciledUncertain::Stale);
    }
    if link.is_ancestor(&existing.commit_oid, tip)? {
        return Ok(ReconciledUncertain::AcceptedClear(existing));
    }
    if existing.fetched_tip.as_ref() != Some(tip) {
        return Ok(ReconciledUncertain::DisplacedClear(existing));
    }
    Ok(ReconciledUncertain::StillInFlight(existing))
}

pub(super) fn clear_matching_uncertain(
    store: &BoardStore,
    ws_lock: &BoardWsLock<'_>,
    expected: &UncertainPush,
) -> Result<(), Error> {
    if let Ok(Some(current)) = UncertainPush::read(store.dir())
        && current == *expected
    {
        ws_lock.clear_uncertain_push()?;
    }
    Ok(())
}

pub(super) fn verify_binding_unchanged(
    reloaded: &BoardBinding,
    expected: &BoardBinding,
) -> Result<(), Error> {
    if reloaded.binding_epoch != expected.binding_epoch || reloaded.endpoint != expected.endpoint {
        return Err(Error::SyncConflict(
            "board binding changed concurrently; retry the command".to_owned(),
        ));
    }
    Ok(())
}

pub fn pull_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let transport_lock = store.lock_transport(lock_deadline, cancel)?;
    let binding = transport_lock.binding().clone();
    let mut link = Link::new_board(&transport_lock, SyncDirection::PullOnly)?;
    let mut rebuild = Rebuild::Available;
    loop {
        match pull_board_once(store, &mut link, &binding, validator, lock_deadline, cancel) {
            Ok(outcome) => return Ok(outcome),
            Err(error) if rebuild.consume_for_damage(&error) => {
                link.rebuild()?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn pull_board_once<V: BoardValidator>(
    store: &BoardStore,
    link: &mut Link<'_>,
    binding: &BoardBinding,
    validator: &mut V,
    lock_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let Some(tip) = link.fetch()? else {
        return Err(Error::ManifestMissing(format!(
            "bound board ref {} is missing on {}",
            binding.ref_name,
            link.url_text()
        )));
    };
    let listing = link.listing(&tip)?;
    let reconciled = reconcile_uncertain_push(link, binding, &tip, store.dir())?;
    let uncertain = reconciled.summary();

    // Declare validated state OUTSIDE ws_lock so ws_lock always drops first.
    let validated_state: V::State;
    let merge = {
        let ws_lock = store.lock_ws(lock_deadline, cancel)?;
        verify_binding_unchanged(ws_lock.binding(), binding)?;
        let merge = merge_board_segments(link, &tip, ws_lock.binding(), &listing)?;
        match &reconciled {
            ReconciledUncertain::AcceptedClear(up) | ReconciledUncertain::DisplacedClear(up) => {
                clear_matching_uncertain(store, &ws_lock, up)?;
            }
            ReconciledUncertain::None
            | ReconciledUncertain::StillInFlight(_)
            | ReconciledUncertain::Stale => {}
        }
        let meta = BoardMeta {
            last_sync: Some(utc_now(&store.workspace().settings.clock)),
            published_state: Some(merge.published_state.clone()),
        };
        ws_lock.write_meta(&meta)?;
        validated_state =
            validator.validate_after_merge(&ws_lock, SyncDirection::PullOnly, merge.progress)?;
        merge
    };
    Ok(BoardPullOutcome {
        tip,
        pulled: merge.pulled,
        progress: merge.progress,
        forks: merge.forks,
        uncertain,
        rebuilt: link.rebuilt.clone(),
        binding: binding.clone(),
        state: validated_state,
    })
}
