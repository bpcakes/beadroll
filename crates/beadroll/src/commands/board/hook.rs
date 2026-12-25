mod notice;
mod stdin;

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    BoardCaller, BoardProjection, InboxLimit, InboxOptions, plan_board_inbox_scoped,
};
use beadroll_core::code::Code;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{
    BoardActorOptions, BoardBinding, BoardIdentityMode, BoardLockStatus, BoardRegistry, BoardStore,
    BoardWsLock, ColdReplayPolicy, HarnessProbe, RegistryEntry, Settings, board_lock_status,
    boards_root, current_project, derive_board_actor, is_board_pull_fresh,
    load_board_cursor_readonly, load_board_snapshot_readonly_with_policy,
};
use beadroll_sync::{
    BoardStateValidator, BoardValidated, BoardValidator, Error as SyncError, MergeProgress,
    SyncDirection, ThrottledBoardPull, pull_board_if_stale,
};

use super::{BoardAgent, BoardContext, HookArgs, resolve_alias_in};
use crate::cli::{RunLifetime, read_hook_input, write_hook_notice};

const HOOK_PULL_THROTTLE: Duration = Duration::from_secs(15);
const HOOK_LOCK_WAIT: Duration = Duration::from_millis(50);
const HOOK_MAX_PULL_DURATION: Duration = Duration::from_secs(3);
const HOOK_MIN_PULL_BUDGET: Duration = Duration::from_millis(150);
const HOOK_MIN_FALLBACK_RESERVE: Duration = Duration::from_millis(50);
const HOOK_MAX_FALLBACK_RESERVE: Duration = Duration::from_millis(500);
const HOOK_COLD_REPLAY_MIN_BUDGET: Duration = Duration::from_millis(250);

struct HookBoardValidator {
    inner: BoardStateValidator,
    deadline: Deadline,
}

impl HookBoardValidator {
    fn new(deadline: Deadline) -> Self {
        Self {
            inner: BoardStateValidator::new(),
            deadline,
        }
    }
}

impl BoardValidator for HookBoardValidator {
    type State = Option<BoardValidated>;

    fn validate_after_merge(
        &mut self,
        ws_lock: &BoardWsLock<'_>,
        direction: SyncDirection,
        progress: MergeProgress,
    ) -> Result<Option<BoardValidated>, SyncError> {
        if self
            .deadline
            .remaining()
            .is_some_and(|rem| rem < HOOK_COLD_REPLAY_MIN_BUDGET)
        {
            return Ok(None);
        }
        self.inner
            .validate_after_merge(ws_lock, direction, progress)
            .map(Some)
    }

    fn after_unlock(&mut self) {
        self.inner.after_unlock();
    }
}

/// A pull can refresh local segments and caches. The hook never pushes or advances cursors.
pub(crate) fn hook(
    ctx: &BoardContext,
    args: HookArgs,
    deadline: Deadline,
    cancel: &Arc<Cancel>,
    run_lifetime: RunLifetime,
) {
    let _ = run_inner(ctx, args, deadline, cancel, run_lifetime);
}

fn run_inner(
    ctx: &BoardContext,
    args: HookArgs,
    deadline: Deadline,
    cancel: &Arc<Cancel>,
    run_lifetime: RunLifetime,
) -> Option<()> {
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    // Phase 1: Optional stdin JSON payload (always read for Antigravity and Cursor because their
    // hooks run from ~/.gemini/config or ~/.cursor and pass workspace paths on stdin; skipped for
    // Claude/Codex when env/flags already fix identity and thread).
    let needs_stdin = matches!(args.agent, BoardAgent::Antigravity | BoardAgent::Cursor)
        || (explicit_handle_override(ctx).is_none()
            && ctx.original.var("BEAD_AGENT").is_none()
            && ctx.original.var("BEAD_THREAD").is_none());
    let stdin_payload = if needs_stdin {
        read_hook_input(&ctx.detached.git, |bytes| {
            stdin::parse_hook_input(args.agent, bytes)
        })
        .unwrap_or_default()
    } else {
        stdin::HookStdinPayload::default()
    };
    if stdin_payload.skip_turn || cancel.check().is_err() || deadline.expired() {
        return None;
    }

    let registry = read_registry_lock_free(&ctx.detached)?;
    let alias = resolve_alias_in(ctx, &registry, args.board.as_deref()).ok()?;
    let entry = registry.boards.get(&alias)?;
    let store = BoardStore::open_entry(Arc::clone(&ctx.detached), &alias, entry).ok()?;

    // Phase 2: Best-effort project discovery bounded by the shared deadline (never runs `ps`).
    let project = discover_hook_project(ctx, args.agent, stdin_payload.cwd.as_deref(), deadline);
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    // Phase 3: Throttled PullOnly with fallback reserve, cache refresh under ws.lock, and
    // budget-guarded replay. Hard sync errors fail silently without emitting stale notices.
    let (binding, projection) = load_hook_snapshot(ctx, entry, &store, deadline, cancel)?;
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    let caller = resolve_hook_caller(
        ctx,
        &HookCallerInput {
            harness: args.agent,
            entry,
            machine_handle: registry.handle.as_deref(),
            replica: binding.replica,
            project: project.as_deref(),
            stdin_session: stdin_payload.session_id.as_deref(),
            deadline,
            cancel,
        },
    )?;
    let now = ctx.detached.clock.real_ms();
    let cursor = load_board_cursor_readonly(&store, &projection, &caller, now).ok()?;
    let plan = plan_board_inbox_scoped(
        &alias,
        &projection,
        &cursor,
        &caller,
        project.as_deref(),
        args.scope,
        InboxOptions {
            limit: InboxLimit::from_cli(notice::MAX_NOTICE_ITEMS),
            body_budget_bytes: usize::MAX,
        },
    );

    // Phase 4: Format <= 512 B single-line untrusted metadata notice (zero bodies).
    let explicit_handle = explicit_handle_override(ctx).map(|_| caller.handle());
    let line = notice::format_notice_for_agent(
        args.agent,
        notice::NoticeTarget {
            board_alias: &alias,
            prefix: &binding.prefix,
            scope: args.scope,
            explicit_handle,
        },
        &projection,
        &plan,
    )?;
    // Phase 5: fstat(1)-guarded bounded stdout write without mutating fd 1 flags.
    write_hook_notice(&ctx.detached.git, line, run_lifetime);
    Some(())
}

fn discover_hook_project(
    ctx: &BoardContext,
    agent: BoardAgent,
    stdin_cwd: Option<&Path>,
    deadline: Deadline,
) -> Option<String> {
    if let Some(dir) = stdin_cwd
        && matches!(agent, BoardAgent::Antigravity | BoardAgent::Cursor)
        && dir.is_dir()
    {
        let mut adjusted = (*ctx.original).clone();
        adjusted.cwd = dir.to_path_buf();
        adjusted.git = adjusted.git.with_dir(dir.to_path_buf());
        if let Some(found) = current_project(&adjusted, deadline) {
            return Some(found);
        }
    }
    current_project(&ctx.original, deadline)
}

fn read_registry_lock_free(settings: &Settings) -> Option<BoardRegistry> {
    let boards_dir = boards_root(settings).ok()?;
    let meta = std::fs::symlink_metadata(&boards_dir).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    BoardRegistry::read(&boards_dir).ok()
}

fn compute_pull_deadline(deadline: Deadline) -> Option<Deadline> {
    match deadline.remaining() {
        None => Some(Deadline::after(HOOK_MAX_PULL_DURATION)),
        Some(remaining) => {
            let reserve =
                (remaining / 4).clamp(HOOK_MIN_FALLBACK_RESERVE, HOOK_MAX_FALLBACK_RESERVE);
            let pull_budget = remaining
                .saturating_sub(reserve)
                .min(HOOK_MAX_PULL_DURATION);
            if pull_budget < HOOK_MIN_PULL_BUDGET {
                return None;
            }
            Some(Deadline::after(pull_budget).min(deadline))
        }
    }
}

fn load_hook_snapshot(
    ctx: &BoardContext,
    entry: &RegistryEntry,
    store: &BoardStore,
    deadline: Deadline,
    cancel: &Arc<Cancel>,
) -> Option<(BoardBinding, BoardProjection)> {
    let now_ns = ctx.detached.clock.real_ns();
    if let Some(pull_deadline) = compute_pull_deadline(deadline)
        && board_lock_status(store) == BoardLockStatus::Available
        && !is_board_pull_fresh(store.dir(), now_ns, HOOK_PULL_THROTTLE)
    {
        let mut pull_settings = (*ctx.detached).clone();
        pull_settings.git = pull_settings
            .git
            .tighten_limits(pull_deadline, Some(cancel));
        if let Ok(pull_store) =
            BoardStore::open(Arc::new(pull_settings), &entry.dir, &entry.generation)
        {
            let mut validator = HookBoardValidator::new(pull_deadline);
            match pull_board_if_stale(
                &pull_store,
                &mut validator,
                HOOK_LOCK_WAIT,
                HOOK_PULL_THROTTLE,
            ) {
                Ok(ThrottledBoardPull::Pulled(pulled)) => {
                    let pulled = *pulled;
                    if let Some(validated) = pulled.state {
                        return Some((pulled.binding, validated.into_board_projection()));
                    }
                }
                Ok(ThrottledBoardPull::Fresh) => {}
                Err(err) => {
                    if !matches!(err.code(), Code::RemoteUnreachable | Code::Timeout) {
                        return None;
                    }
                }
            }
        }
        if cancel.check().is_err() || deadline.expired() {
            return None;
        }
    }

    if cancel.check().is_err() || deadline.expired() {
        return None;
    }
    load_board_snapshot_readonly_with_policy(
        store,
        ColdReplayPolicy::AllowIfRemaining(HOOK_COLD_REPLAY_MIN_BUDGET),
    )
    .ok()
    .flatten()
}

fn explicit_handle_override(ctx: &BoardContext) -> Option<&OsStr> {
    ctx.actor_flag
        .as_deref()
        .or_else(|| ctx.original.var("BEAD_ACTOR"))
}

struct HookCallerInput<'a> {
    harness: BoardAgent,
    entry: &'a RegistryEntry,
    machine_handle: Option<&'a str>,
    replica: ReplicaId,
    project: Option<&'a str>,
    stdin_session: Option<&'a str>,
    deadline: Deadline,
    cancel: &'a Arc<Cancel>,
}

fn resolve_hook_caller(ctx: &BoardContext, input: &HookCallerInput<'_>) -> Option<BoardCaller> {
    // Share canonical actor derivation with normal `bead board` commands while passing the CLI
    // harness name as the zero-subprocess `nearest` callback (never spawning `ps`).
    let options = BoardActorOptions {
        as_handle: None,
        actor_flag: ctx.actor_flag.as_deref(),
        mode: BoardIdentityMode::Read,
        terminal: ctx.terminal,
        harness_probe: HarnessProbe::Allow,
        board_handle: input.entry.handle.as_deref(),
        machine_handle: input.machine_handle,
        store_replica: input.replica,
        explicit_project: Some(input.project.unwrap_or("")),
    };
    let harness_name = input.harness.as_str();
    let identity = derive_board_actor(
        &ctx.original,
        options,
        input.deadline,
        Some(input.cancel),
        &|_| Ok(Some(harness_name)),
    )
    .ok()?;
    if explicit_handle_override(ctx).is_some() || ctx.original.var("BEAD_AGENT").is_some() {
        return Some(identity.caller);
    }
    if identity.actor.thread.is_none()
        && let Some(agent) = identity.actor.agent
        && let Some(session) = input.stdin_session
    {
        return BoardCaller::by_session(agent, session.to_owned(), identity.actor.name);
    }
    Some(identity.caller)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn compute_pull_deadline_reserves_tail_for_cached_fallback() {
        assert!(compute_pull_deadline(Deadline::Never).is_some());
        let tight = Deadline::At(Instant::now() + Duration::from_millis(120));
        assert!(compute_pull_deadline(tight).is_none());

        let medium = Deadline::At(Instant::now() + Duration::from_millis(400));
        let pull_dl = compute_pull_deadline(medium).expect("400ms leaves pull budget");
        let pull_rem = pull_dl.remaining().unwrap();
        assert!(pull_rem <= Duration::from_millis(310), "{pull_rem:?}");
        assert!(pull_rem >= Duration::from_millis(200), "{pull_rem:?}");

        let long = Deadline::At(Instant::now() + Duration::from_secs(8));
        let capped = compute_pull_deadline(long).expect("8s caps pull duration");
        assert!(capped.remaining().unwrap() <= HOOK_MAX_PULL_DURATION);
    }
}
