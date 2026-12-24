use std::cell::OnceCell;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{InboxLimit, InboxOptions, ThreadStatus, plan_board_inbox};
use beadroll_core::json::{Fields, Value};
use beadroll_git::Deadline;
use beadroll_store::{
    BoardActorOptions, BoardIdentityMode, BoardRegistry, BoardStore, ColdReplayPolicy,
    HarnessLookup, HarnessProbe, RegistryEntry, Settings, TerminalPresence, boards_root,
    current_project, derive_board_actor, load_board_cursor_readonly,
    load_board_snapshot_readonly_with_policy, nearest_harness_in_env, run_ps_in_env,
};

use crate::cli::env;
use crate::commands::board::{BOARD_SANDBOX_HINT, PendingCounts};

const PRIME_PROJECT_TIMEOUT: Duration = Duration::from_secs(2);
const PRIME_HARNESS_TIMEOUT: Duration = Duration::from_secs(1);
const PRIME_SUMMARY_COLD_BUDGET: Duration = Duration::from_secs(2);

pub(super) struct BoardSummaryEntry {
    alias: String,
    is_default: bool,
    counts: Option<BoardCounts>,
}

struct BoardCounts {
    pending: PendingCounts,
    unread: usize,
    open_threads: usize,
}

pub(super) struct BoardsPrimeSummary {
    pub(super) line: String,
    pub(super) sandbox_note: String,
    pub(super) entries: Vec<BoardSummaryEntry>,
}

impl From<BoardSummaryEntry> for Value {
    fn from(entry: BoardSummaryEntry) -> Value {
        let mut fields = Fields::new()
            .with("alias", entry.alias)
            .with("default", entry.is_default)
            .with("available", entry.counts.is_some());
        if let Some(counts) = entry.counts {
            fields = fields
                .with("pending", counts.pending.active as i64)
                .with("snoozed", counts.pending.snoozed as i64)
                .with_some(
                    "snoozes_unavailable",
                    counts.pending.unavailable.then_some(true),
                )
                .with("unread", counts.unread as i64)
                .with("open_threads", counts.open_threads as i64);
        }
        fields.into_value()
    }
}

struct SummaryScan<'a> {
    settings: &'a Settings,
    detached: Arc<Settings>,
    machine_handle: Option<&'a str>,
    actor_flag: Option<&'a OsStr>,
    terminal: TerminalPresence,
    explicit_project: &'a str,
    cold_budget_deadline: Deadline,
    nearest: &'a HarnessLookup<'a>,
    now_ms: u64,
}

/// Produce an offline, strictly lock-free multi-board summary for `bead prime` using
/// `load_board_snapshot_readonly_with_policy`. Returns `None` when no boards are joined so
/// Format 1 `bead prime` output remains byte-for-byte unchanged.
///
/// Strict zero-journal-strings invariant: output includes ONLY validated local board aliases,
/// integer counts, static command pointers, and a static sandbox hint — never journal bodies,
/// channels, handles, or remote URLs.
pub(super) fn summarize_joined_boards(
    settings: &Settings,
    actor_flag: Option<&OsStr>,
) -> Option<BoardsPrimeSummary> {
    let boards_dir = boards_root(settings).ok()?;
    let meta = std::fs::symlink_metadata(&boards_dir).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let registry = BoardRegistry::read(&boards_dir).ok()?;
    if registry.boards.is_empty() {
        return None;
    }
    let detached = Arc::new(settings.detached().ok()?);
    let now_ms = detached.clock.real_ms();
    let project_deadline = Deadline::after(PRIME_PROJECT_TIMEOUT).min(settings.git.deadline());
    let project = current_project(settings, project_deadline);

    // Memoize bounded nearest-harness discovery once across all boards so `bead prime` matches
    // `bead board pending`/`inbox` in env-less PTYs and nested-harness terminals.
    let parent_pid = std::os::unix::process::parent_id();
    let harness_cache: OnceCell<Option<&'static str>> = OnceCell::new();
    let nearest =
        |probe_env: &beadroll_git::Env| -> Result<Option<&'static str>, beadroll_store::Error> {
            if let Some(&cached) = harness_cache.get() {
                return Ok(cached);
            }
            let harness_deadline = Deadline::after(PRIME_HARNESS_TIMEOUT).min(probe_env.deadline());
            let bounded = probe_env.tighten_limits(harness_deadline, probe_env.cancellation());
            let found = match nearest_harness_in_env(parent_pid, &bounded, &run_ps_in_env) {
                Ok(name) => name,
                Err(beadroll_store::Error::Cancelled) => {
                    return Err(beadroll_store::Error::Cancelled);
                }
                Err(_) => None,
            };
            let _ = harness_cache.set(found);
            Ok(found)
        };

    let cold_budget_deadline =
        Deadline::after(PRIME_SUMMARY_COLD_BUDGET).min(settings.git.deadline());
    let scan = SummaryScan {
        settings,
        detached,
        machine_handle: registry.handle.as_deref(),
        actor_flag,
        terminal: env::terminal_presence(),
        explicit_project: project.as_deref().unwrap_or(""),
        cold_budget_deadline,
        nearest: &nearest,
        now_ms,
    };

    let mut entries = Vec::with_capacity(registry.boards.len());
    let mut parts = Vec::with_capacity(registry.boards.len());

    for (alias, entry) in &registry.boards {
        let is_default = registry.default.as_deref() == Some(alias.as_str());
        let counts = read_board_counts(&scan, alias, entry);
        match &counts {
            Some(c) => parts.push(format!(
                "{alias} ({} pending{}, {} unread)",
                c.pending.active,
                c.pending.note(),
                c.unread
            )),
            None => parts.push(format!("{alias} (unavailable)")),
        }
        entries.push(BoardSummaryEntry {
            alias: alias.clone(),
            is_default,
            counts,
        });
    }

    let line = format!(
        "Boards (offline): {}; run `bead board pending --all-boards`, `bead board inbox --all-boards`, or `bead board prime`.",
        parts.join(", ")
    );
    let sandbox_note = format!("Board sandbox note: {BOARD_SANDBOX_HINT}");
    Some(BoardsPrimeSummary {
        line,
        sandbox_note,
        entries,
    })
}

fn read_board_counts(
    scan: &SummaryScan<'_>,
    alias: &str,
    entry: &RegistryEntry,
) -> Option<BoardCounts> {
    let store = BoardStore::open_entry(Arc::clone(&scan.detached), alias, entry).ok()?;
    let policy = if scan.cold_budget_deadline.expired() {
        ColdReplayPolicy::CacheOnly
    } else {
        ColdReplayPolicy::Allow
    };
    let (binding, projection) = load_board_snapshot_readonly_with_policy(&store, policy)
        .ok()
        .flatten()?;
    let options = BoardActorOptions {
        as_handle: None,
        actor_flag: scan.actor_flag,
        mode: BoardIdentityMode::Read,
        terminal: scan.terminal,
        harness_probe: HarnessProbe::Allow,
        board_handle: entry.handle.as_deref(),
        machine_handle: scan.machine_handle,
        store_replica: binding.replica,
        explicit_project: Some(scan.explicit_project),
    };
    let identity = derive_board_actor(
        scan.settings,
        options,
        scan.settings.git.deadline(),
        scan.settings.git.cancellation(),
        scan.nearest,
    )
    .ok()?;
    let pending = PendingCounts::read(&store, &projection, &identity.caller, scan.now_ms);
    let open_threads = projection
        .threads()
        .iter()
        .filter(|&(&uid, thread)| {
            !projection.root_retracted(uid) && thread.status() == ThreadStatus::Open
        })
        .count();
    let cursor =
        load_board_cursor_readonly(&store, &projection, &identity.caller, scan.now_ms).ok()?;
    let plan = plan_board_inbox(
        alias,
        &projection,
        &cursor,
        &identity.caller,
        identity.project.as_deref(),
        InboxOptions {
            limit: InboxLimit::from_cli(1),
            body_budget_bytes: 0,
            ..InboxOptions::default()
        },
    );
    Some(BoardCounts {
        pending,
        unread: plan.total_unseen,
        open_threads,
    })
}
