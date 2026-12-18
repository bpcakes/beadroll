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
    invalidate_published_state_or_annotate, prune_contradicted_published_state,
    should_invalidate_published_state,
};
use super::merge::{BoardMergeAcc, BoardMergeScope, merge_board_segments};
use super::probe::utc_now;
use crate::error::Error;
use crate::link::{BoardFetchDirtyState, Link, MergeProgress, SyncDirection};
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
    generation: String,
    binding_epoch: u64,
    endpoint: String,
    ssh_command: Option<String>,
    tip: Oid,
}

impl SeededTip {
    pub(super) fn from_binding(binding: &BoardBinding, tip: Oid) -> Self {
        Self {
            generation: binding.generation.clone(),
            binding_epoch: binding.binding_epoch,
            endpoint: binding.endpoint.clone(),
            ssh_command: binding.ssh_command.clone(),
            tip,
        }
    }

    pub(super) fn matches(&self, binding: &BoardBinding) -> bool {
        self.generation == binding.generation
            && self.binding_epoch == binding.binding_epoch
            && self.endpoint == binding.endpoint
            && self.ssh_command == binding.ssh_command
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
    if let Some(current) = UncertainPush::read(store.dir())?
        && current == *expected
    {
        ws_lock.clear_uncertain_push()?;
    }
    Ok(())
}

pub(super) fn clear_reconciled_uncertain(
    store: &BoardStore,
    ws_lock: &BoardWsLock<'_>,
    reconciled: &ReconciledUncertain,
) -> Result<(), Error> {
    if let ReconciledUncertain::AcceptedClear(up) | ReconciledUncertain::DisplacedClear(up) =
        reconciled
    {
        clear_matching_uncertain(store, ws_lock, up)?;
    }
    Ok(())
}

pub(crate) fn verify_binding_unchanged(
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
enum LockBudget {
    Until(Deadline),
    PerLock(Duration),
}

impl LockBudget {
    fn deadline(self, env_deadline: Deadline) -> Deadline {
        match self {
            Self::Until(deadline) => deadline.min(env_deadline),
            Self::PerLock(wait) => Deadline::after(wait).min(env_deadline),
        }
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
    let git_env = &store.workspace().settings.git;
    let env_deadline = git_env.deadline();
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let transport_lock = store.lock_transport(lock_budget.deadline(env_deadline), cancel)?;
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
    let git_env = &store.workspace().settings.git;
    let env_deadline = git_env.deadline();
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let transport_lock = store.lock_transport(lock_budget.deadline(env_deadline), cancel)?;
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
    let git_env = &store.workspace().settings.git;
    let env_deadline = git_env.deadline();
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let transport_lock = store.lock_transport(lock_budget.deadline(env_deadline), cancel)?;
    pull_board_under_transport(store, &transport_lock, validator, lock_budget)
}

fn pull_board_under_transport<V: BoardValidator>(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    validator: &mut V,
    lock_budget: LockBudget,
) -> Result<BoardPullOutcome<V::State>, Error> {
    let git_env = &store.workspace().settings.git;
    let env_deadline = git_env.deadline();
    let cancel = git_env.cancellation().map(Arc::as_ref);
    recover_pending_rekey_under_transport(
        store,
        transport_lock,
        lock_budget.deadline(env_deadline),
        cancel,
    )?;
    let binding = transport_lock.binding().clone();
    let mut link = Link::new_board(transport_lock, SyncDirection::PullOnly)?;
    let mut rebuild = Rebuild::Available;
    let mut acc = BoardMergeAcc::default();
    let prior_tip = link.remote_ref_tip().ok().flatten();
    loop {
        match pull_board_once(store, &mut link, &binding, validator, lock_budget, &mut acc) {
            Ok((tip, uncertain, state)) => {
                // Keep packfiles bounded on read-only machines once ws.lock is released.
                let tip_changed = prior_tip.as_ref() != Some(&tip);
                if (acc.progress == MergeProgress::Merged || tip_changed)
                    && let Err(err) = link.maintain_board()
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
                    rebuilt: link.rebuilt.clone(),
                    binding,
                    state,
                    seeded,
                });
            }
            Err(error) if rebuild.consume_for_damage(&error) => {
                link.rebuild()?;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) enum RoundTip {
    Seeded(Oid),
    Fetched(Oid),
}

impl RoundTip {
    pub(super) fn oid(&self) -> &Oid {
        match self {
            Self::Seeded(oid) | Self::Fetched(oid) => oid,
        }
    }

    pub(crate) fn into_oid(self) -> Oid {
        match self {
            Self::Seeded(oid) | Self::Fetched(oid) => oid,
        }
    }
}

pub(crate) fn fetch_and_list_round(
    store: &BoardStore,
    link: &mut Link<'_>,
    binding: &BoardBinding,
    seeded: Option<SeededTip>,
) -> Result<(RoundTip, Vec<TreeEntry>), Error> {
    if let Some(seed) = seeded {
        link.prepare_board_repository()?;
        let seed_tip = seed.tip().clone();
        if link.remote_ref_tip()? == Some(seed_tip.clone()) && link.has_commit(&seed_tip)? {
            match link.check_board_manifest(&seed_tip) {
                Ok(()) => {
                    let listing = link.listing(&seed_tip)?;
                    return Ok((RoundTip::Seeded(seed_tip), listing));
                }
                Err(err) if matches!(err, Error::SyncRepoDamaged(_)) || err.interrupted() => {
                    return Err(err);
                }
                Err(_) => {}
            }
        }
    }
    let tip = match link.fetch() {
        Ok(Some(tip)) => tip,
        Ok(None) => {
            let dirty = link.take_board_fetch_dirty();
            let err = Error::ManifestMissing(format!(
                "bound board ref {} is missing on {}",
                binding.ref_name,
                link.url_text()
            ));
            return Err(invalidate_published_state_or_annotate(
                store, link, binding, dirty, err,
            ));
        }
        Err(err) => {
            let format_mismatch = link.take_board_format_mismatch();
            let dirty = link.take_board_fetch_dirty();
            if format_mismatch
                || dirty == BoardFetchDirtyState::MarkFailed
                || should_invalidate_published_state(&err)
            {
                return Err(invalidate_published_state_or_annotate(
                    store, link, binding, dirty, err,
                ));
            }
            return Err(err);
        }
    };
    let dirty = link.take_board_fetch_dirty();
    let listing = match link.listing(&tip) {
        Ok(listing) => listing,
        Err(err) => {
            if should_invalidate_published_state(&err) {
                return Err(invalidate_published_state_or_annotate(
                    store, link, binding, dirty, err,
                ));
            }
            return Err(err);
        }
    };
    Ok((RoundTip::Fetched(tip), listing))
}

fn pull_board_once<V: BoardValidator>(
    store: &BoardStore,
    link: &mut Link<'_>,
    binding: &BoardBinding,
    validator: &mut V,
    lock_budget: LockBudget,
    acc: &mut BoardMergeAcc,
) -> Result<(Oid, UncertainResolution, V::State), Error> {
    let (round_tip, listing) = fetch_and_list_round(store, link, binding, None)?;
    let tip = round_tip.into_oid();
    let reconciled = reconcile_uncertain_push(link, binding, &tip, store.dir())?;
    let uncertain = reconciled.summary();
    let git_env = &store.workspace().settings.git;
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let ws_deadline = lock_budget.deadline(git_env.deadline());

    // Declare validated state OUTSIDE ws_lock so ws_lock always drops first.
    let validated_result: Result<V::State, Error> = (|| {
        let ws_lock = store.lock_ws(ws_deadline, cancel)?;
        verify_binding_unchanged(ws_lock.binding(), binding)?;
        prune_contradicted_published_state(store.dir(), &ws_lock, ws_lock.binding(), &listing)?;
        let merge = merge_board_segments(
            link,
            &tip,
            ws_lock.binding(),
            &listing,
            BoardMergeScope::AllReplicas,
            acc,
        )?;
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
            published_state: Some(merge.published_state),
        };
        ws_lock.write_meta(&meta)?;
        if let Some(lock) = link.board_transport_lock() {
            let _ = lock.clear_publication_dirty();
        }
        validator.validate_after_merge(&ws_lock, SyncDirection::PullOnly, acc.progress)
    })();
    validator.after_unlock();
    let validated_state = validated_result?;
    store.workspace().settings.git.check()?;
    Ok((tip, uncertain, validated_state))
}
