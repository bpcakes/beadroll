use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::BoardProjection;
use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, redact_urls_in_text};
use beadroll_store::{
    BoardBinding, BoardReadSnapshot, BoardStore, RegistryEntry, Settings, is_board_last_sync_fresh,
    load_board_snapshot_readonly_reusing,
};
use beadroll_sync::{BoardStateValidator, ThrottledBoardPull, pull_board_if_last_sync_stale};

use crate::commands::board::{BoardScope, Freshness, PullMode};
use crate::commands::{ExitKind, Failure, counted};

const WAIT_PULL_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MULTI_BOARD_MIN_PULL_BUDGET: Duration = Duration::from_millis(500);
const MULTI_BOARD_MAX_PULL_BUDGET: Duration = Duration::from_secs(5);
const MULTI_BOARD_MIN_REMAINING_SLICE: Duration = Duration::from_millis(100);
const MULTI_BOARD_POLL_CONCURRENCY: usize = 8;
const MAX_BACKOFF_SECS: u64 = 60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BackoffKind {
    #[default]
    None,
    Transient,
    NonTransient,
}

#[derive(Clone, Default)]
pub(super) struct PollTracker {
    pub(super) snapshot: Option<Arc<BoardReadSnapshot>>,
    pub(super) backoff_step: u32,
    pub(super) next_pull_after: Option<Deadline>,
    pub(super) backoff_kind: BackoffKind,
    pub(super) last_warned_code: Option<Code>,
}

impl PollTracker {
    fn load_local(
        &mut self,
        store: &BoardStore,
    ) -> Result<(BoardBinding, Arc<BoardProjection>), beadroll_store::Error> {
        let read = load_board_snapshot_readonly_reusing(store, self.snapshot.as_ref())?;
        let loaded = (read.binding().clone(), Arc::clone(read.projection()));
        self.snapshot = Some(read);
        Ok(loaded)
    }

    pub(super) fn clear_failure(&mut self) {
        self.backoff_step = 0;
        self.next_pull_after = None;
        self.backoff_kind = BackoffKind::None;
        self.last_warned_code = None;
    }

    pub(super) fn record_backoff(&mut self, interval: Duration, kind: BackoffKind) {
        let wait = backoff_duration(interval, self.backoff_step);
        self.backoff_step = self.backoff_step.saturating_add(1);
        self.next_pull_after = Some(Deadline::after(wait));
        self.backoff_kind = kind;
    }

    pub(super) fn dedupe_warning(&mut self, code: Code, message: String) -> Option<Failure> {
        if self.last_warned_code == Some(code) {
            None
        } else {
            self.last_warned_code = Some(code);
            Some(Failure::new(code, message))
        }
    }
}

pub(super) struct WaitBoardTarget {
    pub(super) alias: String,
    pub(super) entry: RegistryEntry,
    pub(super) machine_handle: Option<String>,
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
    Unavailable {
        warning: Option<Failure>,
        error: Failure,
    },
}

pub(super) fn is_fatal_limit_error(err: &Failure, overall_deadline: Deadline) -> bool {
    err.exit_kind() == ExitKind::Interrupted
        || (err.code == Code::Timeout && overall_deadline.expired())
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

fn per_board_pull_budget(
    scope: BoardScope,
    interval: Duration,
    overall_deadline: Deadline,
) -> Option<Duration> {
    match scope {
        BoardScope::Single => None,
        BoardScope::Multi => {
            let base = interval
                .saturating_mul(4)
                .clamp(MULTI_BOARD_MIN_PULL_BUDGET, MULTI_BOARD_MAX_PULL_BUDGET);
            match overall_deadline.remaining() {
                Some(rem) => {
                    let half = (rem / 2).max(MULTI_BOARD_MIN_REMAINING_SLICE.min(rem));
                    Some(base.min(half))
                }
                None => Some(base),
            }
        }
    }
}

pub(super) fn open_board_with_limits(
    detached: &Settings,
    alias: &str,
    entry: &RegistryEntry,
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
    Ok(BoardStore::open_entry(Arc::new(settings), alias, entry)?)
}

fn backoff_duration(interval: Duration, step: u32) -> Duration {
    let shift = step.min(5);
    let factor = 1u32 << shift;
    let max = Duration::from_secs(MAX_BACKOFF_SECS).max(interval);
    interval.saturating_mul(factor).min(max)
}

fn fresh_retry_hint(store: &BoardStore, ctx: &PollContext<'_>) -> Option<Duration> {
    let now_ns = ctx.detached.clock.real_ns();
    is_board_last_sync_fresh(store.dir(), now_ns, ctx.interval)
        .map(|rem| rem.max(Duration::from_millis(25).min(ctx.interval)))
}

pub(super) fn poll_boards_parallel<'a>(
    targets: impl Iterator<Item = (&'a WaitBoardTarget, &'a mut PollTracker)>,
    ctx: &PollContext<'_>,
) -> Vec<Result<BoardPollOutcome, Failure>> {
    let mut items: Vec<_> = targets
        .map(|(target, tracker)| (target.alias.as_str(), &target.entry, tracker))
        .collect();
    if ctx.scope != BoardScope::Multi || ctx.pull_mode == PullMode::Local || items.len() <= 1 {
        return items
            .iter_mut()
            .map(|(alias, entry, tracker)| poll_one_board(alias, entry, tracker, ctx))
            .collect();
    }
    let mut results: Vec<Result<BoardPollOutcome, Failure>> = Vec::with_capacity(items.len());
    for chunk in items.chunks_mut(MULTI_BOARD_POLL_CONCURRENCY) {
        let mut chunk_results = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunk.len());
            for (alias, entry, tracker) in chunk.iter_mut() {
                let alias = *alias;
                let entry = *entry;
                let tracker: &mut PollTracker = tracker;
                handles.push(scope.spawn(move || poll_one_board(alias, entry, tracker, ctx)));
            }
            let mut out = Vec::with_capacity(handles.len());
            for handle in handles {
                match handle.join() {
                    Ok(res) => out.push(res),
                    Err(_) => out.push(Err(Failure::new(
                        Code::Io,
                        "board poll worker terminated unexpectedly",
                    ))),
                }
            }
            out
        });
        results.append(&mut chunk_results);
    }
    results
}

fn poll_one_board(
    alias: &str,
    entry: &RegistryEntry,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
) -> Result<BoardPollOutcome, Failure> {
    let cancel = ctx.detached.git.cancellation().map(Arc::as_ref);
    check_wait_limits(ctx.overall_deadline, cancel)?;

    let local_store =
        match open_board_with_limits(ctx.detached, alias, entry, ctx.overall_deadline, None) {
            Ok(store) => store,
            Err(err) => return handle_local_error(alias, tracker, ctx, err, None),
        };

    if ctx.pull_mode == PullMode::Local {
        return load_local_fresh(&local_store, alias, tracker, ctx, None);
    }

    if let Some(until) = tracker.next_pull_after
        && !until.expired()
    {
        return match tracker.backoff_kind {
            BackoffKind::NonTransient => Ok(BoardPollOutcome::Unavailable {
                warning: None,
                error: Failure::new(
                    tracker.last_warned_code.unwrap_or(Code::Config),
                    format!("board {alias} is unavailable; waiting for retry backoff"),
                ),
            }),
            BackoffKind::Transient | BackoffKind::None => {
                fallback_local(&local_store, alias, tracker, ctx, None)
            }
        };
    }

    if let Some(retry_in) = fresh_retry_hint(&local_store, ctx) {
        return load_local_fresh(&local_store, alias, tracker, ctx, Some(retry_in));
    }

    let net_cap = per_board_pull_budget(ctx.scope, ctx.interval, ctx.overall_deadline);
    let pull_deadline = match net_cap {
        Some(budget) => Deadline::after(budget).min(ctx.overall_deadline),
        None => ctx.overall_deadline,
    };
    let pull_store =
        match open_board_with_limits(ctx.detached, alias, entry, pull_deadline, net_cap) {
            Ok(store) => store,
            Err(err) => return handle_local_error(alias, tracker, ctx, err, None),
        };
    let lock_wait = net_cap.map_or(WAIT_PULL_LOCK_TIMEOUT, |cap| {
        cap.min(WAIT_PULL_LOCK_TIMEOUT)
    });

    ctx.detached.failpoints.hit("wait.before-transport-pull");
    let mut validator = BoardStateValidator::new();
    match pull_board_if_last_sync_stale(&pull_store, &mut validator, lock_wait, ctx.interval) {
        Ok(ThrottledBoardPull::Fresh) => {
            let hint = fresh_retry_hint(&local_store, ctx);
            load_local_fresh(&local_store, alias, tracker, ctx, hint)
        }
        Ok(ThrottledBoardPull::Pulled(pulled)) => {
            tracker.snapshot = None;
            tracker.clear_failure();
            let mut warnings = Vec::new();
            if !pulled.forks.is_empty() {
                warnings.push(Failure::new(
                    Code::JournalFork,
                    format!(
                        "remote board {alias} forked {}; local copies archived",
                        counted(pulled.forks.len(), "replica segment", "replica segments")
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
        Err(err) => handle_pull_error(&local_store, alias, tracker, ctx, err, cancel),
    }
}

fn handle_pull_error(
    local_store: &BoardStore,
    alias: &str,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
    err: beadroll_sync::Error,
    cancel: Option<&Cancel>,
) -> Result<BoardPollOutcome, Failure> {
    check_wait_limits(ctx.overall_deadline, cancel)?;
    let failure = Failure::from(err);
    if is_fatal_limit_error(&failure, ctx.overall_deadline) || failure.code == Code::NotJoined {
        return Err(failure);
    }
    let transient = matches!(failure.code, Code::RemoteUnreachable | Code::Timeout);
    if !transient {
        if ctx.scope == BoardScope::Single {
            return Err(failure);
        }
        tracker.record_backoff(ctx.interval, BackoffKind::NonTransient);
        let msg = format!(
            "board {alias} cannot be refreshed ({}): {}; pausing delivery for this board until it recovers",
            failure.code.as_str(),
            redact_urls_in_text(&failure.message)
        );
        let warning = tracker.dedupe_warning(failure.code, msg);
        return Ok(BoardPollOutcome::Unavailable {
            warning,
            error: failure,
        });
    }
    if ctx.scope == BoardScope::Multi {
        tracker.record_backoff(ctx.interval, BackoffKind::Transient);
    }
    let msg = format!(
        "could not refresh board {alias} ({}): {}; using local state",
        failure.code.as_str(),
        redact_urls_in_text(&failure.message)
    );
    let warning = tracker.dedupe_warning(failure.code, msg);
    fallback_local(local_store, alias, tracker, ctx, warning)
}

fn load_local_fresh(
    local_store: &BoardStore,
    alias: &str,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
    next_wake_hint: Option<Duration>,
) -> Result<BoardPollOutcome, Failure> {
    match tracker.load_local(local_store) {
        Ok((binding, projection)) => {
            tracker.clear_failure();
            Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
                binding,
                projection,
                freshness: Freshness::Fresh,
                warnings: Vec::new(),
                next_wake_hint,
            })))
        }
        Err(err) => handle_local_error(alias, tracker, ctx, err.into(), None),
    }
}

fn fallback_local(
    local_store: &BoardStore,
    alias: &str,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
    warning: Option<Failure>,
) -> Result<BoardPollOutcome, Failure> {
    match tracker.load_local(local_store) {
        Ok((binding, projection)) => Ok(BoardPollOutcome::Loaded(Box::new(LoadedBoard {
            binding,
            projection,
            freshness: Freshness::Stale,
            warnings: warning.into_iter().collect(),
            next_wake_hint: None,
        }))),
        Err(err) => handle_local_error(alias, tracker, ctx, err.into(), warning),
    }
}

fn handle_local_error(
    alias: &str,
    tracker: &mut PollTracker,
    ctx: &PollContext<'_>,
    failure: Failure,
    pull_warning: Option<Failure>,
) -> Result<BoardPollOutcome, Failure> {
    if is_fatal_limit_error(&failure, ctx.overall_deadline)
        || failure.code == Code::NotJoined
        || ctx.scope == BoardScope::Single
    {
        return Err(failure);
    }
    tracker.record_backoff(ctx.interval, BackoffKind::NonTransient);
    let warning = pull_warning.or_else(|| {
        let msg = format!(
            "board {alias} local store unreadable ({}): {}",
            failure.code.as_str(),
            redact_urls_in_text(&failure.message)
        );
        tracker.dedupe_warning(failure.code, msg)
    });
    Ok(BoardPollOutcome::Unavailable {
        warning,
        error: failure,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_failures_are_deduplicated_only_when_their_warning_was_emitted() {
        let settings = Settings::from_process(
            Default::default(),
            None,
            Default::default(),
            "/".into(),
            &|_| None,
        )
        .unwrap();
        let ctx = PollContext {
            detached: &Arc::new(settings),
            pull_mode: PullMode::Online,
            scope: BoardScope::Multi,
            interval: Duration::from_secs(1),
            overall_deadline: Deadline::Never,
        };
        let mut tracker = PollTracker::default();
        let pull = tracker.dedupe_warning(Code::RemoteUnreachable, "offline".to_owned());
        let local = Failure::new(Code::Config, "unreadable");
        let mut fail = |prior| {
            let BoardPollOutcome::Unavailable { warning, error } =
                handle_local_error("ops", &mut tracker, &ctx, local.clone(), prior).unwrap()
            else {
                panic!("an unreadable board must pause delivery");
            };
            assert_eq!(error, local);
            warning.map(|w| w.code)
        };
        assert_eq!(fail(pull), Some(Code::RemoteUnreachable));
        assert_eq!(fail(None), Some(Code::Config));
        assert_eq!(fail(None), None);
        assert_eq!(tracker.backoff_kind, BackoffKind::NonTransient);
        assert_eq!(tracker.backoff_step, 3);
    }
}
