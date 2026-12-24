use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardStore, BoardTransportLock, UncertainPush, is_board_last_sync_fresh,
    is_board_pull_fresh, record_hook_pull_attempt,
};

use super::merge::BoardMergeAcc;
use super::on_store::{LockWait, OnStore, completed, suspended};
use super::protocol::{self, Pulled};
use super::remote::BoardRemote;
use super::{BoardValidator, NoopBoardValidator};
use crate::error::Error;
use crate::link::{Link, MergeProgress, SyncDirection};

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
    binding: Arc<BoardBinding>,
    tip: Oid,
}

impl SeededTip {
    pub(super) fn from_binding(binding: &BoardBinding, tip: Oid) -> Self {
        Self {
            binding: Arc::new(binding.clone()),
            tip,
        }
    }

    pub(super) fn matches(&self, binding: &BoardBinding) -> bool {
        self.binding.as_ref() == binding
    }

    pub(crate) fn verify_binding(&self, binding: &BoardBinding) -> Result<(), Error> {
        verify_binding_unchanged(binding, &self.binding)
    }

    pub(super) fn tip(&self) -> &Oid {
        &self.tip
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
    seeded: SeededTip,
}

impl<S> BoardPullOutcome<S> {
    pub fn seeded_tip(&self) -> SeededTip {
        self.seeded.clone()
    }
}

pub(crate) enum ReconciledUncertain {
    None,
    AcceptedClear(UncertainPush),
    DisplacedClear(UncertainPush),
    StillInFlight(UncertainPush),
    Stale,
}

impl ReconciledUncertain {
    pub(super) fn judge(existing: UncertainPush, tip: &Oid, landing: Landing) -> Self {
        if landing == Landing::Landed {
            Self::AcceptedClear(existing)
        } else if existing.fetched_tip.as_ref() != Some(tip) {
            Self::DisplacedClear(existing)
        } else {
            Self::StillInFlight(existing)
        }
    }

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

fn is_null_oid(oid: &Oid) -> bool {
    oid.as_str().bytes().all(|b| b == b'0')
}

pub(crate) fn reconcile_uncertain_push(
    remote: &mut dyn BoardRemote,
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
    let valid_lease = existing
        .fetched_tip
        .as_ref()
        .is_some_and(|lease| lease.format() == binding.object_format && !is_null_oid(lease));
    if existing.binding_epoch != binding.binding_epoch
        || existing.endpoint != binding.endpoint
        || existing.commit_oid.format() != binding.object_format
        || is_null_oid(&existing.commit_oid)
        || !valid_lease
        || !existing.commit_published.matches_binding(binding)
    {
        return Ok(ReconciledUncertain::Stale);
    }
    let landing = if remote.includes(tip, &existing.commit_oid)? {
        Landing::Landed
    } else {
        Landing::Absent
    };
    Ok(ReconciledUncertain::judge(existing, tip, landing))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Landing {
    Landed,
    Absent,
}

pub(crate) fn verify_binding_unchanged(
    reloaded: &BoardBinding,
    expected: &BoardBinding,
) -> Result<(), Error> {
    if reloaded != expected {
        return Err(Error::SyncConflict(
            "board binding changed concurrently; retry the command".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn recover_pending_rekey_under_transport(
    store: &BoardStore,
    _transport_lock: &BoardTransportLock<'_>,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<(), Error> {
    if store.has_pending_rekey()? {
        let ws_lock = store.lock_ws(deadline, cancel)?;
        drop(ws_lock);
    }
    Ok(())
}

pub fn pull_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_deadline: Deadline,
) -> Result<BoardPullOutcome<V::State>, Error> {
    pull_board_inner(store, validator, LockWait::Until(lock_deadline))
}

/// Pull remote board segments using a fresh per-lock wait budget on each lock acquisition
/// (`transport.lock`, pending-rekey recovery, and post-fetch `ws.lock`), each clamped by the
/// store `Env`'s overall deadline. This prevents slow healthy network fetches from expiring the
/// subsequent `ws.lock` acquisition and discarding merged data.
pub fn pull_board_with_lock_wait<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_wait: Duration,
) -> Result<BoardPullOutcome<V::State>, Error> {
    pull_board_inner(store, validator, LockWait::PerLock(lock_wait))
}

#[derive(Debug)]
pub enum ThrottledBoardPull<S> {
    Fresh,
    Pulled(Box<BoardPullOutcome<S>>),
}

/// Pull remote board segments only when `meta.json.last_sync` is not within `interval`,
/// re-checking freshness strictly under `transport.lock` so concurrent `board wait` watchers
/// share one fetch instead of stampeding.
pub fn pull_board_if_last_sync_stale<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_wait: Duration,
    interval: Duration,
) -> Result<ThrottledBoardPull<V::State>, Error> {
    let waits = LockWait::PerLock(lock_wait);
    let transport_lock = waits.lock_transport(store)?;
    let now_ns = store.workspace().settings.clock.real_ns();
    if is_board_last_sync_fresh(store.dir(), now_ns, interval).is_some() {
        return Ok(ThrottledBoardPull::Fresh);
    }
    let outcome = pull_board_under_transport(store, &transport_lock, validator, waits)?;
    Ok(ThrottledBoardPull::Pulled(Box::new(outcome)))
}

/// Pull remote board segments only when neither `meta.json.last_sync` nor `hook-pull-attempt` is
/// within `throttle`, re-checking freshness strictly under `transport.lock` so concurrent hooks do
/// not stampede and failing remotes back off without modifying Format 2 `meta.json`.
pub fn pull_board_if_stale<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_wait: Duration,
    throttle: Duration,
) -> Result<ThrottledBoardPull<V::State>, Error> {
    let waits = LockWait::PerLock(lock_wait);
    let transport_lock = waits.lock_transport(store)?;
    let now_ns = store.workspace().settings.clock.real_ns();
    if is_board_pull_fresh(store.dir(), now_ns, throttle) {
        return Ok(ThrottledBoardPull::Fresh);
    }
    match pull_board_under_transport(store, &transport_lock, validator, waits) {
        Ok(outcome) => Ok(ThrottledBoardPull::Pulled(Box::new(outcome))),
        Err(err) => {
            // Only back off on transient network/timeout failures; never throttle hard binding or
            // integrity errors (e.g. ManifestMissing) so subsequent hooks do not serve stale cache.
            if matches!(err.code(), Code::RemoteUnreachable | Code::Timeout) {
                record_hook_pull_attempt(store, store.workspace().settings.clock.real_ns());
            }
            Err(err)
        }
    }
}

fn pull_board_inner<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    waits: LockWait,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let transport_lock = waits.lock_transport(store)?;
    pull_board_under_transport(store, &transport_lock, validator, waits)
}

fn pull_board_under_transport<V: BoardValidator>(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    validator: &mut V,
    waits: LockWait,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let (deadline, cancel) = waits.limits(store);
    recover_pending_rekey_under_transport(store, transport_lock, deadline, cancel)?;
    let mut link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    pull_board_from(&mut link, transport_lock, validator, waits)
}

pub(super) fn pull_board_from<V: BoardValidator>(
    remote: &mut dyn BoardRemote,
    transport_lock: &BoardTransportLock<'_>,
    validator: &mut V,
    waits: LockWait,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let on = OnStore::new(
        transport_lock,
        remote,
        validator,
        |_, _| {},
        waits,
        SyncDirection::PullOnly,
    );
    on.pull()
}

impl<V, O> OnStore<'_, V, O>
where
    V: BoardValidator,
    O: FnMut(&BoardBinding, Option<&V::State>),
{
    fn pull(mut self) -> Result<BoardPullOutcome<V::State>, Error> {
        let last_seen = self.remote.last_seen();
        let Pulled {
            tip,
            settled,
            state,
        } = completed(protocol::pull(&mut self)).ok_or_else(suspended)??;
        let git = &self.store.workspace().settings.git;
        git.check()?;
        let BoardMergeAcc {
            pulled,
            progress,
            forks,
        } = self.acc.merge;
        // Keep packfiles bounded on read-only machines once ws.lock is released.
        if (progress == MergeProgress::Merged || last_seen.as_ref() != Some(&tip))
            && let Err(err) = self.remote.maintain()
            && err.interrupted()
        {
            return Err(err);
        }
        git.check()?;
        Ok(BoardPullOutcome {
            seeded: SeededTip::from_binding(&self.binding, tip.clone()),
            tip,
            pulled,
            progress,
            forks,
            uncertain: settled,
            rebuilt: self.remote.rebuilt(),
            binding: self.binding,
            state,
        })
    }
}

/// What a rekey starts from, which merges and records it on its own.
pub(crate) fn fetch_published(
    transport_lock: &BoardTransportLock<'_>,
    remote: &mut dyn BoardRemote,
) -> Result<(Oid, Vec<TreeEntry>), Error> {
    let validator = &mut NoopBoardValidator;
    let mut on = OnStore::new(
        transport_lock,
        remote,
        validator,
        |_, _| {},
        LockWait::Until(Deadline::Never),
        SyncDirection::PullOnly,
    );
    let round = completed(protocol::fetched(&mut on)).ok_or_else(suspended)??;
    Ok((round.oid, round.listing))
}

/// The last step of a fetch that `ready` and the dirty mark have begun.
pub(super) fn fetch_and_list(
    remote: &mut dyn BoardRemote,
    binding: &BoardBinding,
) -> Result<(Oid, Vec<TreeEntry>), Error> {
    let Some(tip) = remote.current()? else {
        return Err(Error::ManifestMissing(format!(
            "bound board ref {} is missing on {}",
            binding.ref_name,
            remote.shown()
        )));
    };
    let listing = remote.listing(&tip)?;
    Ok((tip, listing))
}
