mod notice;
mod stdin;
mod stdout;

use std::ffi::{OsStr, OsString};
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{
    BoardCaller, BoardProjection, InboxLimit, InboxOptions, is_valid_board_handle, plan_board_inbox,
};
use beadroll_core::id::ReplicaId;
use beadroll_core::json;
use beadroll_core::text::strip;
use beadroll_core::time::parse_timestamp_nanos;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{
    BoardBinding, BoardLockStatus, BoardMeta, BoardRegistry, BoardStore, BoardWsLock, Clock,
    ColdReplayPolicy, MAX_HANDLE_BYTES, Settings, board_lock_status, boards_root,
    current_project_for_agent, load_board_cursor_readonly,
    load_board_snapshot_readonly_with_policy, slugify_board_handle,
};
use beadroll_sync::{
    BoardStateValidator, BoardValidated, BoardValidator, Error as SyncError, MergeProgress,
    SyncDirection, pull_board_with_lock_wait,
};

use super::{BoardAgent, BoardContext, HookArgs, now_ms, resolve_alias_in};

const HOOK_PULL_THROTTLE: Duration = Duration::from_secs(15);
const HOOK_LOCK_WAIT: Duration = Duration::from_millis(50);
const HOOK_MIN_PULL_BUDGET: Duration = Duration::from_millis(200);
const HOOK_COLD_REPLAY_MIN_BUDGET: Duration = Duration::from_millis(250);
const MAX_AGENT_PREFIX_BYTES: usize = MAX_HANDLE_BYTES - 9;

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
        let remaining = self.deadline.remaining().unwrap_or(Duration::ZERO);
        if remaining < HOOK_COLD_REPLAY_MIN_BUDGET {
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

/// Run the bounded, read-only `bead board hook` workflow under one absolute `deadline`.
/// Never mutates `$BEAD_HOME/.boards/.../cursors/`, never pushes, and returns silently on any
/// error, timeout, lock contention, or output block.
pub(crate) fn hook(ctx: &BoardContext, args: HookArgs, deadline: Deadline, cancel: &Cancel) {
    let _ = run_inner(ctx, args, deadline, cancel);
}

fn run_inner(
    ctx: &BoardContext,
    args: HookArgs,
    deadline: Deadline,
    cancel: &Cancel,
) -> Option<()> {
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }
    let agent = resolve_hook_agent(&ctx.original, args.agent)?;
    let registry = read_registry_lock_free(&ctx.detached)?;
    let alias = resolve_alias_in(ctx, &registry, args.board.as_deref()).ok()?;
    let entry = registry.boards.get(&alias)?;
    let store = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation).ok()?;

    // Phase 1: Best-effort project discovery bounded by the shared deadline (never runs `ps`).
    let project_agent = explicit_handle_override(ctx)
        .is_none()
        .then_some(agent.as_str());
    let project = current_project_for_agent(&ctx.original, deadline, project_agent);
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    // Phase 2: Optional stdin JSON `session_id` read (capped at min(200 ms, remaining) and 64 KiB).
    let stdin_session = stdin::read_session_id(deadline, cancel);
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    // Phase 3: Throttled PullOnly with cache refresh under ws.lock and budget-guarded replay.
    let (binding, projection) = load_hook_snapshot(&store, &ctx.detached.clock, deadline, cancel)?;
    if cancel.check().is_err() || deadline.expired() {
        return None;
    }

    let caller = resolve_hook_caller(
        ctx,
        args.agent,
        &agent,
        binding.replica,
        project.as_deref(),
        stdin_session.as_deref(),
    )?;
    let now = now_ms(&ctx.detached.clock);
    let cursor = load_board_cursor_readonly(&store, &projection, &caller, now).ok()?;
    let plan = plan_board_inbox(
        &alias,
        &projection,
        &cursor,
        &caller,
        project.as_deref(),
        InboxOptions {
            limit: InboxLimit::from_cli(notice::MAX_NOTICE_ITEMS),
            body_budget_bytes: usize::MAX,
        },
    );

    // Phase 4: Format <= 512 B single-line untrusted metadata notice (zero bodies).
    let line = notice::format_notice(&alias, &binding.prefix, &projection, &plan)?;
    // Phase 5: fstat(1)-guarded bounded stdout write without mutating fd 1 flags.
    stdout::write_bounded(line.as_bytes(), deadline, cancel);
    Some(())
}

fn read_registry_lock_free(settings: &Settings) -> Option<BoardRegistry> {
    let boards_dir = boards_root(settings).ok()?;
    let meta = std::fs::symlink_metadata(&boards_dir).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    BoardRegistry::read(&boards_dir).ok()
}

fn load_hook_snapshot(
    store: &BoardStore,
    clock: &Clock,
    deadline: Deadline,
    cancel: &Cancel,
) -> Option<(BoardBinding, BoardProjection)> {
    if should_attempt_pull(store, clock, deadline) {
        let mut validator = HookBoardValidator::new(deadline);
        if let Ok(pulled) = pull_board_with_lock_wait(store, &mut validator, HOOK_LOCK_WAIT)
            && let Some(validated) = pulled.state
        {
            return Some((pulled.binding, validated.into_board_projection()));
        }
        if cancel.check().is_err() || deadline.expired() {
            return None;
        }
    }

    let remaining = deadline.remaining().unwrap_or(Duration::ZERO);
    if remaining.is_zero() || cancel.check().is_err() {
        return None;
    }
    let policy = if remaining >= HOOK_COLD_REPLAY_MIN_BUDGET {
        ColdReplayPolicy::Allow
    } else {
        ColdReplayPolicy::CacheOnly
    };
    load_board_snapshot_readonly_with_policy(store, policy)
        .ok()
        .flatten()
}

fn should_attempt_pull(store: &BoardStore, clock: &Clock, deadline: Deadline) -> bool {
    let remaining = deadline.remaining().unwrap_or(Duration::ZERO);
    if remaining < HOOK_MIN_PULL_BUDGET {
        return false;
    }
    if board_lock_status(store) == BoardLockStatus::Busy {
        return false;
    }
    if let Ok(meta) = BoardMeta::read(store.dir())
        && is_last_sync_fresh(&meta, clock.real_ns(), HOOK_PULL_THROTTLE)
    {
        return false;
    }
    true
}

fn is_last_sync_fresh(meta: &BoardMeta, now_ns: i128, throttle: Duration) -> bool {
    let Some(last_sync) = meta.last_sync.as_deref() else {
        return false;
    };
    let Some(last_ns) = parse_timestamp_nanos(last_sync) else {
        return false;
    };
    let throttle_ns = i128::try_from(throttle.as_nanos()).unwrap_or(i128::MAX);
    // Clock-backward safe: treat future-dated timestamps (last_ns > now_ns) as stale.
    last_ns <= now_ns && (now_ns - last_ns) < throttle_ns
}

fn resolve_hook_agent(settings: &Settings, fallback: BoardAgent) -> Option<String> {
    let Some(raw) = settings.var("BEAD_AGENT") else {
        return Some(fallback.as_str().to_owned());
    };
    let text = raw.to_str()?;
    let trimmed = strip(text);
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("human") {
        return None;
    }
    if text.bytes().any(|b| matches!(b, b':' | b'@')) {
        return None;
    }
    if is_valid_board_handle(text) && text.len() <= MAX_AGENT_PREFIX_BYTES {
        return Some(text.to_owned());
    }
    slugify_board_handle(trimmed, MAX_AGENT_PREFIX_BYTES).filter(|slug| slug != "human")
}

fn explicit_handle_override(ctx: &BoardContext) -> Option<&OsStr> {
    ctx.actor_flag
        .as_deref()
        .or_else(|| ctx.original.var("BEAD_ACTOR"))
}

fn resolve_hook_caller(
    ctx: &BoardContext,
    harness: BoardAgent,
    agent: &str,
    replica: ReplicaId,
    project: Option<&str>,
    stdin_session: Option<&str>,
) -> Option<BoardCaller> {
    if let Some(raw_explicit) = explicit_handle_override(ctx) {
        let handle = if let Some(text) = raw_explicit.to_str()
            && is_valid_board_handle(text)
        {
            text.to_owned()
        } else {
            slugify_board_handle(&raw_explicit.to_string_lossy(), MAX_HANDLE_BYTES)?
        };
        return BoardCaller::by_handle(handle);
    }

    let handle = match project {
        Some(slug) => {
            let candidate = format!("{agent}-{slug}");
            if is_valid_board_handle(&candidate) {
                candidate
            } else {
                format!("{agent}-{replica}")
            }
        }
        None => format!("{agent}-{replica}"),
    };
    if !is_valid_board_handle(&handle) {
        return None;
    }
    let thread = resolve_hook_thread(&ctx.original, harness, stdin_session);
    match thread {
        Some(thread) => BoardCaller::by_session(agent.to_owned(), thread, handle),
        None => BoardCaller::by_handle(handle),
    }
}

fn resolve_hook_thread(
    settings: &Settings,
    harness: BoardAgent,
    stdin_session: Option<&str>,
) -> Option<String> {
    if let Some(env_thread) = settings
        .var("BEAD_THREAD")
        .and_then(OsStr::to_str)
        .and_then(stdin::validate_session_id)
    {
        return Some(env_thread);
    }
    if let Some(from_stdin) = stdin_session.and_then(stdin::validate_session_id) {
        return Some(from_stdin);
    }
    let env_val: Option<OsString> = match harness {
        BoardAgent::Claude => settings
            .var("CLAUDE_CODE_SESSION_ID")
            .map(OsStr::to_os_string),
        BoardAgent::Codex => settings
            .var("CODEX_THREAD_ID")
            .or_else(|| settings.var("CODEX_SESSION_ID"))
            .map(OsStr::to_os_string),
        BoardAgent::Cursor => settings
            .var("CURSOR_CONVERSATION_ID")
            .map(OsStr::to_os_string),
        BoardAgent::Antigravity => settings
            .var("ANTIGRAVITY_SOURCE_METADATA")
            .and_then(antigravity_root_conversation)
            .or_else(|| {
                settings
                    .var("ANTIGRAVITY_CONVERSATION_ID")
                    .map(OsStr::to_os_string)
            }),
    };
    env_val
        .as_deref()
        .and_then(OsStr::to_str)
        .and_then(stdin::validate_session_id)
}

fn antigravity_root_conversation(metadata: &OsStr) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt as _;
    let parsed = json::parse(metadata.as_bytes()).ok()?;
    let root = parsed.value.get("rootConversationId")?.as_str()?;
    stdin::validate_session_id(root).map(OsString::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_sync_freshness_check_is_clock_backward_safe() {
        let throttle = Duration::from_secs(15);
        let now_s = 1_765_000_000i128;
        let now_ns = now_s * 1_000_000_000;
        let fresh = BoardMeta {
            last_sync: Some(beadroll_core::time::utc_stamp((now_s - 5) as u64)),
            published_state: None,
        };
        let stale = BoardMeta {
            last_sync: Some(beadroll_core::time::utc_stamp((now_s - 20) as u64)),
            published_state: None,
        };
        let future = BoardMeta {
            last_sync: Some(beadroll_core::time::utc_stamp((now_s + 30) as u64)),
            published_state: None,
        };
        assert!(is_last_sync_fresh(&fresh, now_ns, throttle));
        assert!(!is_last_sync_fresh(&stale, now_ns, throttle));
        assert!(!is_last_sync_fresh(&future, now_ns, throttle));
        assert!(!is_last_sync_fresh(&BoardMeta::default(), now_ns, throttle));
    }
}
