mod admin;
mod config;
mod doctor;
mod ops;
mod overview;
mod read;

use std::ffi::{OsStr, OsString};
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::BoardProjection;
use beadroll_core::code::Code;
use beadroll_core::id::ReplicaId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_git::{Deadline, ObjectFormat, display_remote_text, redact_urls_in_text};
use beadroll_store::{
    BoardActorOptions, BoardBinding, BoardIdentity, BoardIdentityMode, BoardRegistry, BoardStore,
    Clock, ForceMode, HarnessProbe, RegistryEntry, SetDefault, Settings, TerminalPresence,
    derive_board_actor, load_board_snapshot_readonly, nearest_harness_in_env, run_ps_in_env,
};
use beadroll_sync::{BoardStateValidator, SshCommandUpdate, pull_board_with_lock_wait};

pub(crate) use admin::{init, join, leave, rebind};
pub(crate) use config::{config, list};
pub(crate) use doctor::doctor;
pub(crate) use ops::{rekey, sync, whoami};
pub(crate) use overview::{channels, prime};
pub(crate) use read::read;

use super::{ExitKind, Failure, Reply};

const READ_PULL_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const IDENTITY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) struct BoardContext {
    pub(crate) original: Arc<Settings>,
    pub(crate) detached: Arc<Settings>,
    pub(crate) terminal: TerminalPresence,
    pub(crate) actor_flag: Option<OsString>,
    pub(crate) parent_pid: u32,
}

#[derive(Debug)]
pub(crate) struct BoardCommandOutput {
    pub(crate) reply: Reply,
    pub(crate) warnings: Vec<Failure>,
}

impl BoardCommandOutput {
    pub(crate) fn ok(reply: Reply) -> Self {
        Self {
            reply,
            warnings: Vec::new(),
        }
    }

    pub(crate) fn with_warnings(reply: Reply, warnings: Vec<Failure>) -> Self {
        Self { reply, warnings }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListScope {
    Active,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullMode {
    Online,
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldChange {
    Keep,
    Set(String),
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LeaveTarget {
    Alias(String),
    Store(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeaveMode {
    Retain,
    Forget(ForceMode),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadTarget {
    All,
    Auto(String),
    Channel(String),
    Thread(String),
}

#[derive(Debug)]
pub(crate) struct InitArgs {
    pub(crate) remote: String,
    pub(crate) alias: Option<String>,
    pub(crate) prefix: String,
    pub(crate) ref_name: String,
    pub(crate) object_format: Option<ObjectFormat>,
    pub(crate) handle: Option<String>,
    pub(crate) ssh_command: Option<String>,
    pub(crate) set_default: SetDefault,
}

#[derive(Debug)]
pub(crate) struct JoinArgs {
    pub(crate) remote: String,
    pub(crate) alias: Option<String>,
    pub(crate) ref_name: String,
    pub(crate) handle: Option<String>,
    pub(crate) ssh_command: Option<String>,
    pub(crate) set_default: SetDefault,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct RebindArgs {
    pub(crate) alias: String,
    pub(crate) new_remote: String,
    pub(crate) ssh_command: SshCommandUpdate,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct ConfigArgs {
    pub(crate) handle: FieldChange,
    pub(crate) default: FieldChange,
    pub(crate) ssh_command: SshCommandUpdate,
    pub(crate) board: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ListArgs {
    pub(crate) scope: ListScope,
}

#[derive(Debug)]
pub(crate) struct LeaveArgs {
    pub(crate) target: LeaveTarget,
    pub(crate) mode: LeaveMode,
}

#[derive(Debug)]
pub(crate) struct SyncArgs {
    pub(crate) board: Option<String>,
}

#[derive(Debug)]
pub(crate) struct RekeyArgs {
    pub(crate) board: Option<String>,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct WhoamiArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
}

#[derive(Debug)]
pub(crate) struct DoctorArgs {
    pub(crate) board: Option<String>,
}

#[derive(Debug)]
pub(crate) struct PrimeArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct ChannelsArgs {
    pub(crate) board: Option<String>,
    pub(crate) scope: ListScope,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct ReadArgs {
    pub(crate) target: ReadTarget,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) kinds: Vec<String>,
    pub(crate) scope: ListScope,
    pub(crate) limit: Option<usize>,
    pub(crate) pull: PullMode,
}

pub(crate) struct SelectedBoard {
    pub(crate) alias: String,
    pub(crate) entry: RegistryEntry,
    pub(crate) store: BoardStore,
    pub(crate) machine_handle: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh,
    Stale,
}

impl Freshness {
    pub(crate) const fn is_stale(self) -> bool {
        matches!(self, Self::Stale)
    }
}

pub(crate) struct ReadSnapshot {
    pub(crate) binding: BoardBinding,
    pub(crate) projection: BoardProjection,
    pub(crate) freshness: Freshness,
    pub(crate) warnings: Vec<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullFallbackNotice {
    Detailed,
    Redacted,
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
    let registry = BoardRegistry::read_and_cleanup(&ctx.detached)?;
    let alias = resolve_alias_in(ctx, &registry, board_flag)?;
    let Some(entry) = registry.boards.get(&alias).cloned() else {
        return Err(not_joined_alias(&alias, &registry));
    };
    let store = BoardStore::open(Arc::clone(&ctx.detached), &entry.dir, &entry.generation)?;
    Ok(SelectedBoard {
        alias,
        entry,
        store,
        machine_handle: registry.handle,
    })
}

pub(crate) fn derive_identity(
    ctx: &BoardContext,
    selected: &SelectedBoard,
    store_replica: ReplicaId,
    as_handle: Option<&OsStr>,
    mode: BoardIdentityMode,
) -> Result<BoardIdentity, Failure> {
    let ppid = ctx.parent_pid;
    let lookup = |env: &beadroll_git::Env| nearest_harness_in_env(ppid, env, &run_ps_in_env);
    let options = BoardActorOptions {
        as_handle,
        actor_flag: ctx.actor_flag.as_deref(),
        mode,
        terminal: ctx.terminal,
        harness_probe: HarnessProbe::Allow,
        board_handle: selected.entry.handle.as_deref(),
        machine_handle: selected.machine_handle.as_deref(),
        store_replica,
        explicit_project: None,
    };
    let deadline = Deadline::after(IDENTITY_PROBE_TIMEOUT).min(ctx.detached.git.deadline());
    let identity = derive_board_actor(
        &ctx.original,
        options,
        deadline,
        ctx.detached.git.cancellation(),
        &lookup,
    )?;
    Ok(identity)
}

fn redact_prime_failure(alias: &str, err: beadroll_sync::Error) -> Failure {
    let raw = Failure::from(err);
    if raw.exit_kind() == ExitKind::Interrupted {
        return raw;
    }
    let mut redacted = Failure::new(
        raw.code,
        format!(
            "board {alias} could not be refreshed ({}); run `bead board doctor --board {alias}` or `bead board sync --board {alias}`",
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

pub(crate) fn now_ms(clock: &Clock) -> u64 {
    u64::try_from(clock.real_ns() / 1_000_000).unwrap_or(0)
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

pub(crate) fn string_warnings(messages: &[String]) -> Vec<Failure> {
    messages
        .iter()
        .map(|msg| Failure::new(Code::Config, msg.clone()))
        .collect()
}
