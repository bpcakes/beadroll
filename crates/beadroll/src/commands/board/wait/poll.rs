use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::board::BoardProjection;
use beadroll_core::code::Code;
use beadroll_core::time::parse_timestamp_nanos;
use beadroll_git::{Cancel, Deadline, redact_urls_in_text};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, Clock, Settings, load_board_snapshot_readonly,
};
use beadroll_sync::{BoardStateValidator, pull_board_with_lock_wait};

use crate::commands::Failure;
use crate::commands::board::{BoardScope, Freshness, PullMode, SelectedBoard};

const WAIT_PULL_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MULTI_BOARD_MIN_PULL_BUDGET: Duration = Duration::from_millis(500);
const MULTI_BOARD_MAX_PULL_BUDGET: Duration = Duration::from_secs(5);
const MAX_BACKOFF_SECS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncThrottle {
    Due,
    Fresh { retry_in: Duration },
}

#[derive(Clone, Debug, Default)]
pub(super) struct PollTracker {
    pub(super) backoff_step: u32,
    pub(super) next_pull_after: Option<Instant>,
    pub(super) last_warned_code: Option<Code>,
}

pub(super) struct PollContext<'a> {
    pub(super) detached: &'a Arc<Settings>,
    pub(super) pull_mode: PullMode,
    pub(super) scope: BoardScope,
    pub(super) interval: Duration,
    pub(super) overall_deadline: Deadline,
}

pub(super) struct LoadedBoard {
    pub(super) binding: BoardBinding,
    pub(super) projection: Arc<BoardProjection>,
    pub(super) freshness: Freshness,
    pub(super) warnings: Vec<Failure>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) enum BoardPollOutcome {
    Loaded(Box<LoadedBoard>),
    Skipped { warning: Option<Failure> },
}

pub(super) fn check_wait_limits(
    overall_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<(), Failure> {
    if let Some(cancel) = cancel {
        cancel.check().map_err(beadroll_store::Error::from)?;
    }
    if overall_deadline.expired() {
        return Err(Failure::from(beadroll_store::Error::Timeout));
    }
    Ok(())
}

pub(super) fn sleep_poll_interval(
    wake: Deadline,
    overall_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<(), Failure> {
    check_wait_limits(overall_deadline, cancel)?;
    let target = wake.min(overall_deadline);
    if let Some(cancel) = cancel {
        cancel
            .sleep_until(target)
            .map_err(beadroll_store::Error::from)?;
    } else if let Some(remaining) = target.remaining()
        && !remaining.is_zero()
    {
        std::thread::sleep(remaining);
    }
    check_wait_limits(overall_deadline, cancel)
}

pub(super) fn check_sync_throttle(
    store: &BoardStore,
    clock: &Clock,
    interval: Duration,
) -> SyncThrottle {
    let Ok(meta) = BoardMeta::read(store.dir()) else {
        return SyncThrottle::Due;
    };
    let Some(last_sync) = meta.last_sync.as_deref() else {
        return SyncThrottle::Due;
    };
    let Some(last_ns) = parse_timestamp_nanos(last_sync) else {
        return SyncThrottle::Due;
    };
    let now_ns = clock.real_ns();
    let interval_ns = i128::try_from(interval.as_nanos()).unwrap_or(i128::MAX);
    if last_ns <= now_ns && (now_ns - last_ns) < interval_ns {
        let rem_ns = (interval_ns - (now_ns - last_ns)) as u128;
        let rem = Duration::from_nanos(u64::try_from(rem_ns).unwrap_or(u64::MAX));
        let floor = Duration::from_millis(25).min(interval);
        return SyncThrottle::Fresh {
            retry_in: rem.max(floor),
        };
    }
    SyncThrottle::Due
}

fn per_board_pull_budget(scope: BoardScope, interval: Duration) -> Option<Duration> {
    match scope {
        BoardScope::Single => None,
        BoardScope::Multi => Some(
            interval
                .saturating_mul(4)
                .clamp(MULTI_BOARD_MIN_PULL_BUDGET, MULTI_BOARD_MAX_PULL_BUDGET),
        ),
    }
}

fn open_board_with_limits(
    detached: &Settings,
    selected: &SelectedBoard,
    deadline: Deadline,
    net_cap: Option<Duration>,
) -> Result<BoardStore, Failure> {
    let mut settings = detached.clone();
    settings.git = detached.git.tighten_limits(deadline, None);
    if let Some(cap) = net_cap {
        settings.net_timeout = Some(match settings.net_timeout {
            Some(existing) => existing.min(cap),
            None => cap,
        });
    }
    Ok(BoardStore::open(
        Arc::new(settings),
        &selected.entry.dir,
        &selected.entry.generation,
    )?)
}

fn backoff_duration(interval: Duration, step: u32) -> Duration {
    let shift = step.min(5);
    let factor = 1u32 << shift;
    let max = Duration::from_secs(MAX_BACKOFF_SECS).max(interval);
    interval.saturating_mul(factor).min(max)
}

pub(super) fn poll_one_board(
    selected: &SelectedBoard,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
) -> Result<BoardPollOutcome, Failure> {
    let cancel = ctx.detached.git.cancellation().map(Arc::as_ref);
    check_wait_limits(ctx.overall_deadline, cancel)?;

    let local_store = open_board_with_limits(ctx.detached, selected, ctx.overall_deadline, None)?;

    if ctx.pull_mode == PullMode::Local {
        let (binding, projection) = load_board_snapshot_readonly(&local_store)?;
        return Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
            binding,
            projection: Arc::new(projection),
            freshness: Freshness::Fresh,
            warnings: Vec::new(),
            next_wake_hint: None,
        })));
    }

    if let Some(until) = tracker.next_pull_after
        && Instant::now() < until
    {
        return fallback_local(&local_store, ctx.scope, None, None);
    }

    if let SyncThrottle::Fresh { retry_in } =
        check_sync_throttle(&local_store, &ctx.detached.clock, ctx.interval)
    {
        let (binding, projection) = load_board_snapshot_readonly(&local_store)?;
        return Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
            binding,
            projection: Arc::new(projection),
            freshness: Freshness::Fresh,
            warnings: Vec::new(),
            next_wake_hint: Some(retry_in),
        })));
    }

    let net_cap = per_board_pull_budget(ctx.scope, ctx.interval);
    let pull_deadline = match net_cap {
        Some(budget) => Deadline::after(budget).min(ctx.overall_deadline),
        None => ctx.overall_deadline,
    };
    let pull_store = open_board_with_limits(ctx.detached, selected, pull_deadline, net_cap)?;
    let lock_wait = net_cap.map_or(WAIT_PULL_LOCK_TIMEOUT, |cap| {
        cap.min(WAIT_PULL_LOCK_TIMEOUT)
    });

    let mut validator = BoardStateValidator::new();
    match pull_board_with_lock_wait(&pull_store, &mut validator, lock_wait) {
        Ok(pulled) => {
            tracker.backoff_step = 0;
            tracker.next_pull_after = None;
            tracker.last_warned_code = None;
            let mut warnings = Vec::new();
            if !pulled.forks.is_empty() {
                warnings.push(Failure::new(
                    Code::JournalFork,
                    format!(
                        "remote board {} forked {} replica segment(s); local copies archived",
                        selected.alias,
                        pulled.forks.len()
                    ),
                ));
            }
            Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
                binding: pulled.binding,
                projection: Arc::new(pulled.state.into_board_projection()),
                freshness: Freshness::Fresh,
                warnings,
                next_wake_hint: None,
            })))
        }
        Err(err) => {
            check_wait_limits(ctx.overall_deadline, cancel)?;
            let failure = Failure::from(err);
            if failure.code == Code::NotJoined {
                return Err(failure);
            }
            let transient = matches!(failure.code, Code::RemoteUnreachable | Code::Timeout);
            if !transient && ctx.scope == BoardScope::Single {
                return Err(failure);
            }
            if ctx.scope == BoardScope::Multi {
                let wait = backoff_duration(ctx.interval, tracker.backoff_step);
                tracker.backoff_step = tracker.backoff_step.saturating_add(1);
                tracker.next_pull_after = Some(Instant::now() + wait);
            }
            let warning = if tracker.last_warned_code == Some(failure.code) {
                None
            } else {
                tracker.last_warned_code = Some(failure.code);
                Some(Failure::new(
                    failure.code,
                    format!(
                        "could not refresh board {} ({}): {}; using local state",
                        selected.alias,
                        failure.code.as_str(),
                        redact_urls_in_text(&failure.message)
                    ),
                ))
            };
            fallback_local(&local_store, ctx.scope, warning, None)
        }
    }
}

fn fallback_local(
    local_store: &BoardStore,
    scope: BoardScope,
    warning: Option<Failure>,
    next_wake_hint: Option<Duration>,
) -> Result<BoardPollOutcome, Failure> {
    match load_board_snapshot_readonly(local_store) {
        Ok((binding, projection)) => Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
            binding,
            projection: Arc::new(projection),
            freshness: Freshness::Stale,
            warnings: warning.into_iter().collect(),
            next_wake_hint,
        }))),
        Err(err) => {
            let failure = Failure::from(err);
            if failure.code == Code::NotJoined || scope == BoardScope::Single {
                return Err(failure);
            }
            Ok(BoardPollOutcome::Skipped { warning })
        }
    }
}
