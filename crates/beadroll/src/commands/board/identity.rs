use std::cell::OnceCell;
use std::ffi::{OsStr, OsString};
use std::sync::Arc;

use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, Env};
use beadroll_store::{
    BoardActorOptions, BoardIdentity, BoardIdentityMode, HarnessProbe, Settings, TerminalPresence,
    derive_board_actor, nearest_harness_in_env, run_ps_in_env,
};

use super::SelectedBoard;
use crate::cli::IDENTITY_PROBE_TIMEOUT;
use crate::commands::Failure;

#[derive(Clone, Debug)]
pub(crate) struct BoardContext {
    pub(crate) original: Arc<Settings>,
    pub(crate) detached: Arc<Settings>,
    pub(crate) terminal: TerminalPresence,
    pub(crate) actor_flag: Option<OsString>,
    parent_pid: u32,
    harness: OnceCell<Option<&'static str>>,
    project: OnceCell<String>,
}

impl BoardContext {
    pub(crate) fn new(
        original: Arc<Settings>,
        detached: Arc<Settings>,
        terminal: TerminalPresence,
        actor_flag: Option<OsString>,
        parent_pid: u32,
    ) -> Self {
        Self {
            original,
            detached,
            terminal,
            actor_flag,
            parent_pid,
            harness: OnceCell::new(),
            project: OnceCell::new(),
        }
    }

    pub(crate) fn fresh(&self) -> Self {
        Self::new(
            Arc::clone(&self.original),
            Arc::clone(&self.detached),
            self.terminal,
            self.actor_flag.clone(),
            self.parent_pid,
        )
    }

    fn nearest(&self, env: &Env) -> Result<Option<&'static str>, beadroll_store::Error> {
        if let Some(&cached) = self.harness.get() {
            env.check()?;
            return Ok(cached);
        }
        let name = nearest_harness_in_env(self.parent_pid, env, &run_ps_in_env)?;
        let _ = self.harness.set(name);
        Ok(name)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventHarnessMode {
    OmitOnExplicit,
    ProbeOnExplicit,
}

struct IdentityRequest<'a> {
    board_handle: Option<&'a str>,
    machine_handle: Option<&'a str>,
    store_replica: ReplicaId,
    as_handle: Option<&'a OsStr>,
    mode: BoardIdentityMode,
    event_harness: EventHarnessMode,
    overall_deadline: Deadline,
}

fn derive_identity_inner(
    ctx: &BoardContext,
    req: IdentityRequest<'_>,
) -> Result<BoardIdentity, Failure> {
    let lookup = |env: &Env| match req.mode {
        BoardIdentityMode::Read => ctx.nearest(env),
        BoardIdentityMode::Write => nearest_harness_in_env(ctx.parent_pid, env, &run_ps_in_env),
    };
    let explicit_handle = req.as_handle.is_some()
        || ctx.actor_flag.is_some()
        || ctx.original.var("BEAD_ACTOR").is_some();
    let harness_probe = match (req.mode, req.event_harness, explicit_handle) {
        (BoardIdentityMode::Write, EventHarnessMode::OmitOnExplicit, true) => HarnessProbe::Skip,
        _ => HarnessProbe::Allow,
    };
    let options = BoardActorOptions {
        as_handle: req.as_handle,
        actor_flag: ctx.actor_flag.as_deref(),
        mode: req.mode,
        terminal: ctx.terminal,
        harness_probe,
        board_handle: req.board_handle,
        machine_handle: req.machine_handle,
        store_replica: req.store_replica,
        explicit_project: match req.mode {
            BoardIdentityMode::Read => ctx.project.get().map(String::as_str),
            BoardIdentityMode::Write => None,
        },
    };
    let deadline = Deadline::after(IDENTITY_PROBE_TIMEOUT)
        .min(ctx.detached.git.deadline())
        .min(req.overall_deadline);
    let identity = derive_board_actor(
        &ctx.original,
        options,
        deadline,
        ctx.detached.git.cancellation(),
        &lookup,
    )?;
    // Cache only successful read probes. An explicit empty project means no checkout.
    if req.mode == BoardIdentityMode::Read && !deadline.expired() {
        ctx.project
            .get_or_init(|| identity.project.clone().unwrap_or_default());
    }
    Ok(identity)
}

pub(crate) fn derive_identity_with_deadline(
    ctx: &BoardContext,
    board_handle: Option<&str>,
    machine_handle: Option<&str>,
    store_replica: ReplicaId,
    as_handle: Option<&OsStr>,
    mode: BoardIdentityMode,
    overall_deadline: Deadline,
) -> Result<BoardIdentity, Failure> {
    derive_identity_inner(
        ctx,
        IdentityRequest {
            board_handle,
            machine_handle,
            store_replica,
            as_handle,
            mode,
            event_harness: EventHarnessMode::OmitOnExplicit,
            overall_deadline,
        },
    )
}

pub(crate) fn derive_identity(
    ctx: &BoardContext,
    selected: &SelectedBoard,
    store_replica: ReplicaId,
    as_handle: Option<&OsStr>,
    mode: BoardIdentityMode,
) -> Result<BoardIdentity, Failure> {
    derive_identity_with_deadline(
        ctx,
        selected.entry.handle.as_deref(),
        selected.machine_handle.as_deref(),
        store_replica,
        as_handle,
        mode,
        Deadline::Never,
    )
}

/// Derive write identity for commands that emit journal events, probing the parent process
/// tree on explicit handles so `event_actor()` carries any enclosing agent harness.
pub(crate) fn derive_event_write_identity(
    ctx: &BoardContext,
    selected: &SelectedBoard,
    store_replica: ReplicaId,
    as_handle: Option<&OsStr>,
) -> Result<BoardIdentity, Failure> {
    derive_identity_inner(
        ctx,
        IdentityRequest {
            board_handle: selected.entry.handle.as_deref(),
            machine_handle: selected.machine_handle.as_deref(),
            store_replica,
            as_handle,
            mode: BoardIdentityMode::Write,
            event_harness: EventHarnessMode::ProbeOnExplicit,
            overall_deadline: Deadline::Never,
        },
    )
}
