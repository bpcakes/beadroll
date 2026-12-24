use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, UncertainPush,
    is_board_last_sync_fresh, is_board_pull_fresh, record_hook_pull_attempt,
};

use super::BoardValidator;
use super::ack::{
    FetchMark, invalidate_after_failed_fetch, mark_before_fetch, prune_contradicted_published_state,
};
use super::merge::{BoardMergeAcc, BoardMergeScope, merge_board_segments};
use super::remote::BoardRemote;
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

pub(super) fn clear_reconciled_uncertain(
    store: &BoardStore,
    ws_lock: &BoardWsLock<'_>,
    reconciled: &ReconciledUncertain,
) -> Result<(), Error> {
    let (ReconciledUncertain::AcceptedClear(expected)
    | ReconciledUncertain::DisplacedClear(expected)) = reconciled
    else {
        return Ok(());
    };
    if UncertainPush::read(store.dir())?.as_ref() == Some(expected) {
        ws_lock.clear_uncertain_push()?;
    }
    Ok(())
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

#[derive(Clone, Copy, Debug)]
pub(super) enum LockBudget {
    Until(Deadline),
    PerLock(Duration),
}

impl LockBudget {
    fn limits(self, store: &BoardStore) -> (Deadline, Option<&Cancel>) {
        let env = &store.workspace().settings.git;
        let deadline = match self {
            Self::Until(deadline) => deadline,
            Self::PerLock(wait) => Deadline::after(wait),
        };
        (
            deadline.min(env.deadline()),
            env.cancellation().map(Arc::as_ref),
        )
    }

    fn lock_transport(self, store: &BoardStore) -> Result<BoardTransportLock<'_>, Error> {
        let (deadline, cancel) = self.limits(store);
        Ok(store.lock_transport(deadline, cancel)?)
    }
}

pub fn pull_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    lock_deadline: Deadline,
) -> Result<BoardPullOutcome<V::State>, Error> {
    pull_board_inner(store, validator, LockBudget::Until(lock_deadline))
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
    pull_board_inner(store, validator, LockBudget::PerLock(lock_wait))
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
    let lock_budget = LockBudget::PerLock(lock_wait);
    let transport_lock = lock_budget.lock_transport(store)?;
    let now_ns = store.workspace().settings.clock.real_ns();
    if is_board_last_sync_fresh(store.dir(), now_ns, interval).is_some() {
        return Ok(ThrottledBoardPull::Fresh);
    }
    let outcome = pull_board_under_transport(store, &transport_lock, validator, lock_budget)?;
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
    let lock_budget = LockBudget::PerLock(lock_wait);
    let transport_lock = lock_budget.lock_transport(store)?;
    let now_ns = store.workspace().settings.clock.real_ns();
    if is_board_pull_fresh(store.dir(), now_ns, throttle) {
        return Ok(ThrottledBoardPull::Fresh);
    }
    match pull_board_under_transport(store, &transport_lock, validator, lock_budget) {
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
    lock_budget: LockBudget,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let transport_lock = lock_budget.lock_transport(store)?;
    pull_board_under_transport(store, &transport_lock, validator, lock_budget)
}

fn pull_board_under_transport<V: BoardValidator>(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    validator: &mut V,
    lock_budget: LockBudget,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let (deadline, cancel) = lock_budget.limits(store);
    recover_pending_rekey_under_transport(store, transport_lock, deadline, cancel)?;
    let mut link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    pull_board_from(&mut link, transport_lock, validator, lock_budget)
}

pub(super) fn pull_board_from<V: BoardValidator>(
    remote: &mut dyn BoardRemote,
    transport_lock: &BoardTransportLock<'_>,
    validator: &mut V,
    lock_budget: LockBudget,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let store = transport_lock.store();
    let binding = transport_lock.binding().clone();
    let mut rebuild = Rebuild::Available;
    let mut acc = BoardMergeAcc::default();
    let prior_tip = remote.last_seen();
    loop {
        match pull_board_once(
            transport_lock,
            remote,
            &binding,
            validator,
            lock_budget,
            &mut acc,
        ) {
            Ok((tip, uncertain, state)) => {
                // Keep packfiles bounded on read-only machines once ws.lock is released.
                let tip_changed = prior_tip.as_ref() != Some(&tip);
                if (acc.progress == MergeProgress::Merged || tip_changed)
                    && let Err(err) = remote.maintain()
                    && err.interrupted()
                {
                    return Err(err);
                }
                store.workspace().settings.git.check()?;
                let seeded = SeededTip::from_binding(&binding, tip.clone());
                return Ok(BoardPullOutcome {
                    tip,
                    pulled: acc.pulled,
                    progress: acc.progress,
                    forks: acc.forks,
                    uncertain,
                    rebuilt: remote.rebuilt(),
                    binding,
                    state,
                    seeded,
                });
            }
            Err(error) if rebuild.consume_for_damage(&error) => {
                remote.rebuild()?;
            }
            Err(error) => return Err(error),
        }
    }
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

pub(crate) fn fetch_and_list_round(
    transport: &BoardTransportLock<'_>,
    remote: &mut dyn BoardRemote,
    binding: &BoardBinding,
) -> Result<(Oid, Vec<TreeEntry>), Error> {
    let mut mark = FetchMark::Untouched;
    let fetched = remote
        .ready()
        .and_then(|()| mark_before_fetch(transport, &mut mark))
        .and_then(|()| fetch_and_list(remote, binding));
    fetched.map_err(|error| invalidate_after_failed_fetch(transport, remote, binding, mark, error))
}

fn pull_board_once<V: BoardValidator>(
    transport: &BoardTransportLock<'_>,
    remote: &mut dyn BoardRemote,
    binding: &BoardBinding,
    validator: &mut V,
    lock_budget: LockBudget,
    acc: &mut BoardMergeAcc,
) -> Result<(Oid, UncertainResolution, V::State), Error> {
    let store = transport.store();
    let (tip, listing) = fetch_and_list_round(transport, remote, binding)?;
    let reconciled = reconcile_uncertain_push(remote, binding, &tip, store.dir())?;
    let uncertain = reconciled.summary();
    let (ws_deadline, cancel) = lock_budget.limits(store);

    // Declare validated state OUTSIDE ws_lock so ws_lock always drops first.
    let validated_result: Result<V::State, Error> = (|| {
        let ws_lock = store.lock_ws(ws_deadline, cancel)?;
        verify_binding_unchanged(ws_lock.binding(), binding)?;
        prune_contradicted_published_state(store.dir(), &ws_lock, ws_lock.binding(), &listing)?;
        let merge = merge_board_segments(
            remote,
            ws_lock.workspace(),
            &tip,
            ws_lock.binding(),
            &listing,
            BoardMergeScope::AllReplicas,
            acc,
        )?;
        clear_reconciled_uncertain(store, &ws_lock, &reconciled)?;
        let meta = BoardMeta {
            last_sync: Some(store.workspace().settings.clock.real_utc_stamp()),
            published_state: Some(merge.published_state),
        };
        ws_lock.write_meta(&meta)?;
        let _ = transport.clear_publication_dirty();
        validator.validate_after_merge(&ws_lock, SyncDirection::PullOnly, acc.progress)
    })();
    validator.after_unlock();
    let validated_state = validated_result?;
    store.workspace().settings.git.check()?;
    Ok((tip, uncertain, validated_state))
}
