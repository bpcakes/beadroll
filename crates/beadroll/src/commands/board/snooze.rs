use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::time::{MAX_MILLIS, event_time};
use beadroll_git::Deadline;
use beadroll_store::{
    BoardBinding, BoardIdentity, BoardIdentityMode, BoardRegistryLock, BoardSnoozes, BoardStore,
    ProjectConfigSnapshot,
};
use beadroll_sync::with_locked_board_projection;

use super::read::{read_for_caller, resolve_thread_id_or_fail};
use super::requests::read_for_review;
use super::write::guard;
use super::{
    BoardCommandOutput, BoardContext, PullFallbackNotice, PullMode, READ_PULL_LOCK_TIMEOUT,
    ReadSnapshot, SelectedBoard, SnoozeArgs, derive_identity, display_thread_id, select_board,
    u64_value,
};
use crate::cli::IDENTITY_PROBE_TIMEOUT;
use crate::commands::{Failure, Line, Reply};

pub(crate) struct PendingCounts {
    pub(crate) active: usize,
    pub(crate) snoozed: usize,
    pub(crate) unavailable: bool,
}

impl PendingCounts {
    pub(crate) fn read(
        store: &BoardStore,
        projection: &BoardProjection,
        caller: &BoardCaller,
        now_ms: u64,
    ) -> Self {
        let items = projection.pending_for(caller.handle());
        let reminders = BoardSnoozes::load(store, caller, now_ms).ok();
        let snoozed = reminders.as_ref().map_or(0, |reminders| {
            items
                .iter()
                .filter(|item| reminders.until(projection, item).is_some())
                .count()
        });
        Self {
            active: items.len() - snoozed,
            snoozed,
            unavailable: reminders.is_none(),
        }
    }

    pub(crate) fn note(&self) -> String {
        if self.unavailable {
            ", snoozes unavailable".to_owned()
        } else if self.snoozed != 0 {
            format!(", {} snoozed", self.snoozed)
        } else {
            String::new()
        }
    }
}

pub(super) fn unavailable_warning(alias: &str) -> Failure {
    Failure::new(
        Code::Config,
        format!(
            "Cannot read local snoozes for board {alias}. Showing all pending requests. Check snoozes.json in the board store."
        ),
    )
}

pub(super) fn reminders(
    board: &SelectedBoard,
    caller: &BoardCaller,
    now_ms: u64,
    warnings: &mut Vec<Failure>,
) -> Option<BoardSnoozes> {
    match BoardSnoozes::load(&board.store, caller, now_ms) {
        Ok(reminders) => Some(reminders),
        Err(_) => {
            warnings.push(unavailable_warning(&board.alias));
            None
        }
    }
}

pub(super) fn deadline(now_ms: u64, duration: Duration) -> Result<u64, Failure> {
    u64::try_from(duration.as_nanos().div_ceil(1_000_000))
        .ok()
        .and_then(|delta| now_ms.checked_add(delta))
        .filter(|&until| until <= MAX_MILLIS)
        .ok_or_else(|| {
            Failure::new(
                Code::Validation,
                "--for extends beyond the supported calendar",
            )
        })
}

fn reminder_failure(error: beadroll_store::Error) -> Failure {
    let failure = Failure::from(error);
    if failure.code == Code::Config {
        failure.with_hint(
            "Check snoozes.json in the board store. Moving it aside resets all reminders for this board on this machine.",
        )
    } else {
        failure
    }
}

pub(crate) fn snooze(ctx: &BoardContext, args: SnoozeArgs) -> Result<BoardCommandOutput, Failure> {
    update(ctx, args, Mode::Local)
}

pub(super) enum Mode<'a> {
    Local,
    Triage {
        token: &'a str,
        warn: &'a mut dyn FnMut(&Failure),
    },
}

enum Review<'a> {
    Local(EventId, Option<String>),
    Triage {
        token: &'a str,
        project: ProjectConfigSnapshot,
    },
}

impl Review<'_> {
    fn verify(
        self,
        board: &SelectedBoard,
        binding: &BoardBinding,
        identity: &BoardIdentity,
        current: &BoardProjection,
        thread_id: &str,
    ) -> Result<EventId, Failure> {
        match self {
            Self::Triage { token, project } => {
                let request =
                    guard::request(board, current, binding, identity, thread_id, Some(token))?
                        .ok_or_else(guard::changed)?;
                if !project.unchanged() {
                    return Err(guard::changed());
                }
                Ok(request.thread.uid)
            }
            Self::Local(uid, fingerprint) => {
                let current_uid = resolve_thread_id_or_fail(current, &binding.prefix, thread_id)?;
                if current_uid != uid
                    || BoardSnoozes::request_fingerprint(current, uid, identity.caller.handle())
                        != fingerprint
                {
                    return Err(Failure::new(
                        Code::ExpectationMismatch,
                        "The pending request changed while updating its local snooze.",
                    )
                    .with_hint(
                        "Refresh `bead board pending` and review the current request before retrying.",
                    ));
                }
                Ok(uid)
            }
        }
    }
}

fn prepare<'a>(
    ctx: &BoardContext,
    board: &SelectedBoard,
    args: &SnoozeArgs,
    mode: Mode<'a>,
) -> Result<(ReadSnapshot, BoardIdentity, Review<'a>), Failure> {
    if let Mode::Triage { token, warn } = mode {
        let project = ProjectConfigSnapshot::capture(
            &ctx.original,
            Deadline::after(IDENTITY_PROBE_TIMEOUT).min(ctx.detached.git.deadline()),
            ctx.detached.git.cancellation(),
        )?;
        let (mut snap, viewer) = read_for_review(ctx, board, args.as_handle.as_deref())?;
        // A refresh may have archived a fork even if the request no longer matches.
        for warning in snap.warnings.drain(..) {
            warn(&warning);
        }
        return Ok((snap, viewer.identity, Review::Triage { token, project }));
    }
    let (snap, identity) = read_for_caller(
        ctx,
        board,
        PullMode::Local,
        args.as_handle.as_deref(),
        PullFallbackNotice::Detailed,
    )?;
    let uid = resolve_thread_id_or_fail(&snap.projection, &snap.binding.prefix, &args.thread_id)?;
    let fingerprint =
        BoardSnoozes::request_fingerprint(&snap.projection, uid, identity.caller.handle());
    Ok((snap, identity, Review::Local(uid, fingerprint)))
}

pub(super) fn update(
    ctx: &BoardContext,
    args: SnoozeArgs,
    mode: Mode<'_>,
) -> Result<BoardCommandOutput, Failure> {
    let board = select_board(ctx, args.board.as_deref())?;
    let (snap, identity, review) = prepare(ctx, &board, &args, mode)?;
    drop(snap.projection);
    ctx.detached.failpoints.hit("snooze.before-lock");
    let handle = identity.caller.handle();
    let git = &ctx.detached.git;
    let cancel = git.cancellation().map(Arc::as_ref);
    let mut limit = git.deadline();
    let registry = if matches!(review, Review::Triage { .. }) {
        if derive_identity(
            ctx,
            &board,
            snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Write,
        )? != identity
        {
            return Err(guard::changed());
        }
        limit = limit.min(Deadline::after(READ_PULL_LOCK_TIMEOUT));
        Some(BoardRegistryLock::acquire(&ctx.detached, limit, cancel)?)
    } else {
        None
    };
    let (uid, id, changed, until) =
        with_locked_board_projection(&board.store, limit, cancel, |lock, current| {
            if lock.binding() != &snap.binding {
                return Err(Failure::new(
                    Code::Config,
                    "board binding changed. Refresh pending and retry",
                ));
            }
            let uid = review.verify(&board, &snap.binding, &identity, current, &args.thread_id)?;
            let now = ctx.detached.clock.real_ms();
            let until = args
                .duration
                .map(|duration| deadline(now, duration))
                .transpose()?;
            let changed = lock
                .update_snooze(current, &identity.caller, uid, now, until)
                .map_err(reminder_failure)?;
            Ok((
                uid,
                display_thread_id(current, &snap.binding.prefix, uid),
                changed,
                until,
            ))
        })?;
    drop(registry);
    let message = match until {
        Some(ms) => format!(
            "Snoozed {id} locally for {handle} until {}.",
            event_time(ms)
        ),
        None if changed => format!("Cleared the local snooze on {id} for {handle}."),
        None => format!("No local snooze on {id} for {handle}."),
    };
    let value = Fields::new()
        .with("board", board.alias)
        .with("id", id)
        .with("uid", uid)
        .with("handle", handle)
        .with("changed", changed)
        .with("snoozed_until_ms", until.map(u64_value))
        .with("snoozed_until", until.map(event_time))
        .into_value();
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(value, vec![Line::from(message)]),
        snap.warnings,
    ))
}
