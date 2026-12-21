mod admin;
mod config;
mod details;
mod doctor;
pub(crate) mod fields;
mod hook;
mod identity;
mod inbox;
mod lifecycle;
mod links;
mod onboard;
mod ops;
mod overview;
mod preview;
mod queue;
mod read;
mod requests;
mod search;
mod snooze;
pub(crate) mod triage;
mod types;
mod wait;
mod write;

use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::BoardProjection;
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_git::{Deadline, display_remote_text, redact_urls_in_text};
use beadroll_store::{BoardBinding, BoardRegistry, BoardStore, load_board_snapshot_readonly};
use beadroll_sync::{BoardPublication, BoardStateValidator, pull_board_with_lock_wait};

pub(crate) use admin::{init, join, leave, rebind};
pub(crate) use config::{config, list};
pub(crate) use doctor::doctor;
pub(crate) use hook::hook;
pub(crate) use identity::{BoardContext, derive_identity, derive_identity_with_deadline};
pub(crate) use inbox::inbox;
pub(crate) use lifecycle::{archive, reopen, resolve, retract};
pub(crate) use links::select_issues;
pub(crate) use onboard::{BOARD_SANDBOX_HINT, onboard};
pub(crate) use ops::{rekey, sync, whoami};
pub(crate) use overview::{channels, prime};
pub(crate) use queue::pending;
pub(crate) use read::read;
pub(crate) use search::{SearchArgs, search};
pub(crate) use snooze::{PendingCounts, snooze};
pub(crate) use types::{
    AckArgs, AckMode, AwaitAction, AwaitArgs, BoardAgent, BoardScope, BoardSelect, ChannelsArgs,
    ChoiceArgs, ConfigArgs, FieldChange, Freshness, HookArgs, InboxAdvance, InboxArgs, InitArgs,
    JoinArgs, LeaveArgs, LeaveMode, LeaveTarget, ListArgs, ListScope, OnboardArgs, PendingArgs,
    PendingView, PostArgs, PrimeArgs, PullFallbackNotice, PullMode, ReadArgs, ReadSnapshot,
    ReadTarget, RebindArgs, RekeyArgs, ReplyArgs, RetractArgs, SelectedBoard, SelectedBoards,
    SkippedBoard, SnoozeArgs, StatusTransitionArgs, StreamMode, WaitArgs, WaitTarget, WaitTimeout,
    WhoamiArgs,
};
pub(crate) use wait::wait;
pub(crate) use write::{
    ack, choose, post, reply, review_choice, reviewed_reply, update_awaiting, validate_ask_handles,
    validate_post_channel,
};

use super::{ExitKind, Failure, Line, Outcome, Reply, Streamed};

const READ_PULL_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) enum BoardWarnings {
    Failures(Vec<Failure>),
    Unpublished(String),
}

#[derive(Debug)]
pub(crate) struct BoardCommandOutput {
    pub(crate) outcome: Outcome,
    pub(crate) warnings: BoardWarnings,
    pub(crate) output_deadline: Deadline,
    reply_publication: Option<BoardPublication>,
}

impl BoardCommandOutput {
    pub(crate) fn ok(reply: Reply) -> Self {
        Self::with_warnings(reply, Vec::new())
    }

    pub(crate) fn with_warnings(reply: Reply, warnings: Vec<Failure>) -> Self {
        Self::with_notices(reply, BoardWarnings::Failures(warnings))
    }

    fn with_notices(reply: Reply, warnings: BoardWarnings) -> Self {
        Self {
            outcome: Outcome::Structured(reply),
            warnings,
            output_deadline: Deadline::Never,
            reply_publication: None,
        }
    }

    fn with_config_warnings(fields: Fields, lines: Vec<Line>, messages: Vec<String>) -> Self {
        let warnings = messages
            .iter()
            .map(|message| Failure::new(Code::Config, message.clone()))
            .collect();
        let fields = fields.with_non_empty("warnings", messages);
        Self::with_warnings(Reply::new(fields.into_value(), lines), warnings)
    }

    pub(crate) fn stream(streamed: Streamed, warnings: Vec<Failure>) -> Self {
        Self {
            outcome: Outcome::Stream(streamed),
            warnings: BoardWarnings::Failures(warnings),
            output_deadline: Deadline::Never,
            reply_publication: None,
        }
    }
}

fn display_thread_id(projection: &BoardProjection, prefix: &str, uid: EventId) -> String {
    projection
        .thread_short_id(prefix, uid)
        .unwrap_or_else(|| uid.to_string())
}

fn display_message_id(projection: &BoardProjection, prefix: &str, uid: EventId) -> String {
    projection
        .message_short_id(prefix, uid)
        .unwrap_or_else(|| uid.to_string())
}

pub(crate) fn publication_name(pub_state: BoardPublication) -> &'static str {
    match pub_state {
        BoardPublication::Confirmed => "confirmed",
        BoardPublication::Unconfirmed => "unconfirmed",
        BoardPublication::Unknown => "unknown",
    }
}

pub(crate) fn env_board_alias(ctx: &BoardContext) -> Result<Option<String>, Failure> {
    let Some(raw) = ctx.detached.var("BEAD_BOARD") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let text = raw
        .to_str()
        .ok_or_else(|| Failure::new(Code::Config, "BEAD_BOARD must be valid UTF-8"))?;
    Ok(Some(text.to_owned()))
}

pub(crate) fn resolve_alias_in(
    ctx: &BoardContext,
    registry: &BoardRegistry,
    board_flag: Option<&str>,
) -> Result<String, Failure> {
    if let Some(explicit) = board_flag {
        if registry.boards.contains_key(explicit) {
            return Ok(explicit.to_owned());
        }
        return Err(not_joined_alias(explicit, registry));
    }
    if let Some(from_env) = env_board_alias(ctx)? {
        if registry.boards.contains_key(&from_env) {
            return Ok(from_env);
        }
        return Err(not_joined_alias(&from_env, registry));
    }
    if let Some(default_alias) = &registry.default {
        if registry.boards.contains_key(default_alias) {
            return Ok(default_alias.clone());
        }
        return Err(not_joined_alias(default_alias, registry));
    }
    if registry.boards.is_empty() {
        return Err(Failure::new(
            Code::NotJoined,
            "no boards joined; run `bead board init --remote URL` or `bead board join REMOTE`",
        ));
    }
    let available: Vec<&str> = registry.boards.keys().map(String::as_str).collect();
    Err(Failure::new(
        Code::NotJoined,
        format!(
            "no default board configured (joined: {}); pass `--board ALIAS` or run `bead board config --default ALIAS`",
            available.join(", ")
        ),
    ))
}

fn not_joined_alias(alias: &str, registry: &BoardRegistry) -> Failure {
    if registry.boards.is_empty() {
        Failure::new(
            Code::NotJoined,
            format!(
                "board alias {alias:?} is not joined; run `bead board init --remote URL` or `bead board join REMOTE`"
            ),
        )
    } else {
        let available: Vec<&str> = registry.boards.keys().map(String::as_str).collect();
        Failure::new(
            Code::NotJoined,
            format!(
                "board alias {alias:?} is not joined (available: {})",
                available.join(", ")
            ),
        )
    }
}

pub(crate) fn select_board(
    ctx: &BoardContext,
    board_flag: Option<&str>,
) -> Result<SelectedBoard, Failure> {
    let (registry, registry_key) = BoardRegistry::read_selection(&ctx.detached)?;
    let alias = resolve_alias_in(ctx, &registry, board_flag)?;
    let Some(entry) = registry.boards.get(&alias).cloned() else {
        return Err(not_joined_alias(&alias, &registry));
    };
    ctx.detached.failpoints.hit("board.before-open");
    let store = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)?;
    Ok(SelectedBoard {
        alias,
        entry,
        store,
        registry_key,
        machine_handle: registry.handle,
    })
}

pub(crate) fn record_skipped_board(
    alias: &str,
    err: Failure,
    scope: BoardScope,
    skipped: &mut Vec<SkippedBoard>,
    warnings: &mut Vec<Failure>,
    first_err: &mut Option<Failure>,
) -> Result<(), Failure> {
    if scope != BoardScope::Multi || err.exit_kind() == ExitKind::Interrupted {
        return Err(err);
    }
    let message = redact_urls_in_text(&err.message);
    warnings.push(Failure::new(
        err.code,
        format!("skipping board {alias}: {message}"),
    ));
    skipped.push(SkippedBoard {
        board: alias.to_owned(),
        code: err.code,
        message,
    });
    if first_err.is_none() {
        *first_err = Some(err);
    }
    Ok(())
}

impl BoardScope {
    fn reply(
        self,
        mut fields: Fields,
        lines: Vec<Line>,
        board_names: Vec<String>,
        single_handle: Option<&str>,
        skipped: &[SkippedBoard],
    ) -> Reply {
        if self == Self::Multi {
            fields = fields.with("boards", board_names);
        } else if let Some(board) = board_names.into_iter().next() {
            fields = fields
                .with("board", board)
                .with_some("handle", single_handle);
        }
        let skipped = skipped
            .iter()
            .map(|entry| {
                Fields::new()
                    .with("board", entry.board.as_str())
                    .with("code", entry.code.as_str())
                    .with("message", entry.message.as_str())
                    .into_value()
            })
            .collect();
        Reply::new(
            fields.with_non_empty("skipped", skipped).into_value(),
            lines,
        )
    }
}

fn for_each_joined_board(
    ctx: &BoardContext,
    mut visit: impl FnMut(String, Result<SelectedBoard, Failure>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let (registry, registry_key) = BoardRegistry::read_selection(&ctx.detached)?;
    ctx.detached.git.check_cancel()?;
    if registry.boards.is_empty() {
        return Err(Failure::new(
            Code::NotJoined,
            "no boards joined; run `bead board init --remote URL` or `bead board join REMOTE`",
        ));
    }
    for (alias, entry) in registry.boards {
        ctx.detached.failpoints.hit("board.before-open");
        let board = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)
            .map(|store| SelectedBoard {
                alias: alias.clone(),
                entry,
                store,
                registry_key,
                machine_handle: registry.handle.clone(),
            })
            .map_err(Failure::from);
        ctx.detached.git.check_cancel()?;
        visit(alias, board)?;
    }
    ctx.detached.git.check_cancel()?;
    Ok(())
}

pub(crate) fn select_boards(
    ctx: &BoardContext,
    select: &BoardSelect,
) -> Result<SelectedBoards, Failure> {
    match select {
        BoardSelect::Single(flag) => Ok(SelectedBoards {
            boards: vec![select_board(ctx, flag.as_deref())?],
            scope: BoardScope::Single,
            skipped: Vec::new(),
            warnings: Vec::new(),
        }),
        BoardSelect::All => {
            let mut boards = Vec::new();
            let mut skipped = Vec::new();
            let mut warnings = Vec::new();
            let mut first_err: Option<Failure> = None;
            for_each_joined_board(ctx, |alias, board| {
                match board {
                    Ok(selected) => boards.push(selected),
                    Err(err) => record_skipped_board(
                        &alias,
                        err,
                        BoardScope::Multi,
                        &mut skipped,
                        &mut warnings,
                        &mut first_err,
                    )?,
                }
                Ok(())
            })?;
            if boards.is_empty()
                && let Some(err) = first_err
            {
                return Err(err);
            }
            Ok(SelectedBoards {
                boards,
                scope: BoardScope::Multi,
                skipped,
                warnings,
            })
        }
    }
}

fn redact_prime_failure(alias: &str, err: beadroll_sync::Error) -> Failure {
    let raw = Failure::from(err);
    if raw.exit_kind() == ExitKind::Interrupted {
        return raw;
    }
    let mut redacted = Failure::new(
        raw.code,
        format!(
            "board {alias} could not be refreshed ({})",
            raw.code.as_str()
        ),
    )
    .with_hint(format!(
        "run `bead board doctor --board {alias}` or `bead board sync --board {alias}` to inspect the error"
    ));
    if let Some(retryable) = raw.retryable() {
        redacted = redacted.with_retryable(retryable);
    }
    redacted
}

pub(crate) fn pull_for_read(
    selected: &SelectedBoard,
    mode: PullMode,
    notice: PullFallbackNotice,
) -> Result<ReadSnapshot, Failure> {
    let mut warnings = Vec::new();
    let mut freshness = Freshness::Fresh;

    if mode == PullMode::Online {
        let mut validator = BoardStateValidator::new();
        match pull_board_with_lock_wait(&selected.store, &mut validator, READ_PULL_LOCK_TIMEOUT) {
            Ok(pulled) => {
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
                return Ok(ReadSnapshot {
                    binding: pulled.binding,
                    projection: pulled.state.into_board_projection(),
                    freshness,
                    warnings,
                });
            }
            Err(err) => {
                let code = err.code();
                if matches!(code, Code::RemoteUnreachable | Code::Timeout) {
                    freshness = Freshness::Stale;
                    let msg = match notice {
                        PullFallbackNotice::Detailed => format!(
                            "could not refresh board {} ({}): {}; showing local state",
                            selected.alias,
                            code.as_str(),
                            redact_urls_in_text(&err.to_string())
                        ),
                        PullFallbackNotice::Redacted => format!(
                            "could not refresh board {} ({}); showing local state",
                            selected.alias,
                            code.as_str()
                        ),
                    };
                    warnings.push(Failure::new(code, msg));
                } else {
                    return match notice {
                        PullFallbackNotice::Detailed => Err(err.into()),
                        PullFallbackNotice::Redacted => {
                            Err(redact_prime_failure(&selected.alias, err))
                        }
                    };
                }
            }
        }
    }

    let (binding, projection) = load_board_snapshot_readonly(&selected.store)?;
    Ok(ReadSnapshot {
        binding,
        projection,
        freshness,
        warnings,
    })
}

pub(crate) fn u64_value(value: u64) -> Value {
    Value::Int(Int::from_u64(value))
}

pub(crate) fn safe_remote(binding: &BoardBinding) -> String {
    display_remote_text(OsStr::new(&binding.remote))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefaultMark {
    Default,
    NotDefault,
}

impl DefaultMark {
    pub(crate) fn for_alias(alias: &str, default_alias: Option<&str>) -> Self {
        if default_alias == Some(alias) {
            Self::Default
        } else {
            Self::NotDefault
        }
    }
}

pub(crate) fn binding_fields(
    alias: &str,
    binding: &BoardBinding,
    default_mark: DefaultMark,
) -> Fields {
    Fields::new()
        .with("alias", alias)
        .with("workspace", binding.workspace.as_str())
        .with("store_id", binding.store_id.as_str())
        .with("dir", binding.dir_name())
        .with("prefix", binding.prefix.as_str())
        .with("ref_name", binding.ref_name.as_str())
        .with("kind", binding.kind.as_str())
        .with("object_format", binding.object_format.as_str())
        .with("replica", binding.replica.as_str())
        .with("binding_epoch", u64_value(binding.binding_epoch))
        .with("remote", safe_remote(binding))
        .with(
            "ssh_command",
            binding
                .ssh_command
                .as_deref()
                .map_or(Value::Null, Value::from),
        )
        .with("default", default_mark == DefaultMark::Default)
}
