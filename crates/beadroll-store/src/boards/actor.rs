use std::ffi::OsStr;
use std::sync::Arc;

use beadroll_core::board::{ActorMeta, BoardCaller, is_valid_board_handle};
use beadroll_core::id::ReplicaId;
use beadroll_core::text::strip;
use beadroll_git::{Cancel, Deadline, Env};

use crate::actor::detect_harness_env;
use crate::error::Error;
use crate::project::{MAX_HANDLE_BYTES, slugify_project, try_current_project_for_agent};
use crate::settings::Settings;

const MAX_AGENT_PREFIX_BYTES: usize = MAX_HANDLE_BYTES - 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalPresence {
    Interactive,
    Headless,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardIdentityMode {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessProbe {
    Allow,
    Skip,
}

#[derive(Clone, Copy, Debug)]
pub struct BoardActorOptions<'a> {
    pub as_handle: Option<&'a OsStr>,
    pub actor_flag: Option<&'a OsStr>,
    pub mode: BoardIdentityMode,
    pub terminal: TerminalPresence,
    pub harness_probe: HarnessProbe,
    pub board_handle: Option<&'a str>,
    pub machine_handle: Option<&'a str>,
    pub store_replica: ReplicaId,
    pub explicit_project: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardIdentity {
    pub actor: ActorMeta,
    pub caller: BoardCaller,
    pub project: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExplicitSource {
    AsFlag,
    ActorFlag,
    BeadActorEnv,
}

pub type HarnessLookup<'a> = dyn Fn(&Env) -> Result<Option<&'static str>, Error> + 'a;

pub fn slugify_board_handle(raw: &str, max_bytes: usize) -> Option<String> {
    let limit = max_bytes.min(MAX_HANDLE_BYTES);
    let slug = slugify_project(raw, limit)?;
    let trimmed = slug
        .trim_start_matches(['.', '-', '_'])
        .trim_end_matches(['.', '-']);
    if trimmed.is_empty() || !is_valid_board_handle(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

pub fn derive_board_actor(
    settings: &Settings,
    options: BoardActorOptions<'_>,
    deadline: Deadline,
    cancel: Option<&Arc<Cancel>>,
    nearest: &HarnessLookup<'_>,
) -> Result<BoardIdentity, Error> {
    let mut effective_settings = settings.clone();
    effective_settings.git = settings.git.tighten_limits(deadline, cancel);
    effective_settings.git.check()?;

    let explicit = explicit_handle_input(&effective_settings, options);
    let probe = if explicit.is_some() {
        // Explicit handles never fall back to the human registry default; still inspect
        // BEAD_AGENT and harness env vars without spawning a 12-step ps walk.
        HarnessProbe::Skip
    } else {
        options.harness_probe
    };
    let (detected_agent, detected_thread) =
        detect_board_agent(&effective_settings, options.mode, probe, nearest)?;

    if let Some((source, raw_explicit)) = explicit {
        let handle = resolve_explicit_handle(source, raw_explicit, options.mode)?;
        let project =
            resolve_best_effort_project(&effective_settings, options.explicit_project, None)?;
        let caller = BoardCaller::by_handle(handle.clone()).ok_or_else(|| {
            Error::Config(format!("invalid board handle {handle:?}; pass --as HANDLE"))
        })?;
        return Ok(BoardIdentity {
            actor: ActorMeta {
                name: handle,
                agent: detected_agent,
                thread: detected_thread,
                project: project.clone(),
            },
            caller,
            project,
        });
    }

    if let Some(agent) = detected_agent {
        return derive_agent_identity(&effective_settings, options, agent, detected_thread);
    }

    // Human caller (no BEAD_AGENT, no harness env var, and nearest_harness found no harness).
    if options.mode == BoardIdentityMode::Write && options.terminal == TerminalPresence::Headless {
        return Err(Error::Config(
            "headless human board writes require --as HANDLE, --actor HANDLE, BEAD_ACTOR, or BEAD_AGENT"
                .to_owned(),
        ));
    }

    let handle = resolve_human_default_handle(&effective_settings, options)?;
    let project = resolve_best_effort_project(&effective_settings, options.explicit_project, None)?;
    let caller = BoardCaller::by_handle(handle.clone()).ok_or_else(|| {
        Error::Config(format!("invalid board handle {handle:?}; pass --as HANDLE"))
    })?;
    Ok(BoardIdentity {
        actor: ActorMeta {
            name: handle,
            agent: None,
            thread: None,
            project: project.clone(),
        },
        caller,
        project,
    })
}

fn derive_agent_identity(
    settings: &Settings,
    options: BoardActorOptions<'_>,
    agent: String,
    detected_thread: Option<String>,
) -> Result<BoardIdentity, Error> {
    let project = resolve_agent_project(settings, options.explicit_project, &agent)?;
    let handle = match project.as_deref() {
        Some(slug) => {
            let candidate = format!("{agent}-{slug}");
            if is_valid_board_handle(&candidate) {
                candidate
            } else {
                format!("{agent}-{}", options.store_replica)
            }
        }
        None => format!("{agent}-{}", options.store_replica),
    };
    if !is_valid_board_handle(&handle) {
        return Err(Error::Config(format!(
            "derived agent board handle {handle:?} is invalid; pass --as HANDLE"
        )));
    }
    let caller = match detected_thread.as_deref() {
        Some(thread) => BoardCaller::by_session(agent.clone(), thread.to_owned(), handle.clone())
            .ok_or_else(|| {
            Error::Config(format!(
                "invalid session board identity for agent {agent:?}; pass --as HANDLE"
            ))
        })?,
        None => BoardCaller::by_handle(handle.clone()).ok_or_else(|| {
            Error::Config(format!("invalid board handle {handle:?}; pass --as HANDLE"))
        })?,
    };
    Ok(BoardIdentity {
        actor: ActorMeta {
            name: handle,
            agent: Some(agent),
            thread: detected_thread,
            project: project.clone(),
        },
        caller,
        project,
    })
}

fn detect_board_agent(
    settings: &Settings,
    mode: BoardIdentityMode,
    probe: HarnessProbe,
    nearest: &HarnessLookup<'_>,
) -> Result<(Option<String>, Option<String>), Error> {
    if let Some(raw_agent) = settings.var("BEAD_AGENT") {
        let agent = validate_bead_agent(raw_agent, mode)?;
        let thread = parse_optional_thread(settings.var("BEAD_THREAD"), mode, "BEAD_THREAD")?;
        return Ok((Some(agent), thread));
    }

    let detected = detect_harness_env(settings);

    match detected.as_slice() {
        [] => {
            if probe == HarnessProbe::Allow
                && let Some(harness) = nearest(&settings.git)?
            {
                let thread =
                    parse_optional_thread(settings.var("BEAD_THREAD"), mode, "BEAD_THREAD")?;
                return Ok((Some(harness.to_owned()), thread));
            }
            Ok((None, None))
        }
        [(harness, env_thread)] => {
            let bead_thread =
                parse_optional_thread(settings.var("BEAD_THREAD"), mode, "BEAD_THREAD")?;
            let thread = match bead_thread {
                Some(t) => Some(t),
                None => parse_optional_thread(
                    env_thread.as_deref(),
                    BoardIdentityMode::Read,
                    "harness thread",
                )?,
            };
            Ok((Some((*harness).to_owned()), thread))
        }
        many => {
            let picked = if probe == HarnessProbe::Allow {
                nearest(&settings.git)?
                    .and_then(|name| many.iter().position(|(kind, _)| *kind == name))
                    .unwrap_or(0)
            } else {
                0
            };
            let (harness, env_thread) = &many[picked];
            let bead_thread =
                parse_optional_thread(settings.var("BEAD_THREAD"), mode, "BEAD_THREAD")?;
            let thread = match bead_thread {
                Some(t) => Some(t),
                None => parse_optional_thread(
                    env_thread.as_deref(),
                    BoardIdentityMode::Read,
                    "harness thread",
                )?,
            };
            Ok((Some((*harness).to_owned()), thread))
        }
    }
}

fn validate_bead_agent(raw: &OsStr, mode: BoardIdentityMode) -> Result<String, Error> {
    let Some(text) = raw.to_str() else {
        return Err(Error::Config("BEAD_AGENT must be valid UTF-8".to_owned()));
    };
    let trimmed = strip(text);
    if trimmed.is_empty() {
        return Err(Error::Config(
            "BEAD_AGENT holds only spaces: name the agent, or unset it".to_owned(),
        ));
    }
    if trimmed.eq_ignore_ascii_case("human") {
        return Err(Error::Config(
            "BEAD_AGENT=human is not valid for board commands; unset BEAD_AGENT to act as a human"
                .to_owned(),
        ));
    }
    if text.bytes().any(|b| matches!(b, b':' | b'@')) {
        return Err(Error::Config(format!(
            "BEAD_AGENT {text:?} must not contain ':' or '@'"
        )));
    }
    if is_valid_board_handle(text) && text.len() <= MAX_AGENT_PREFIX_BYTES {
        return Ok(text.to_owned());
    }
    if mode == BoardIdentityMode::Read
        && let Some(slug) = slugify_board_handle(trimmed, MAX_AGENT_PREFIX_BYTES)
        && slug != "human"
    {
        return Ok(slug);
    }
    Err(Error::Config(format!(
        "BEAD_AGENT {text:?} is not a valid lowercase board agent prefix (max {MAX_AGENT_PREFIX_BYTES} bytes)"
    )))
}

fn parse_optional_thread(
    raw: Option<&OsStr>,
    mode: BoardIdentityMode,
    label: &str,
) -> Result<Option<String>, Error> {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some(text) = raw.to_str() else {
        return match mode {
            BoardIdentityMode::Write => Err(Error::Config(format!("{label} must be valid UTF-8"))),
            BoardIdentityMode::Read => Ok(None),
        };
    };
    if strip(text).is_empty() {
        return match mode {
            BoardIdentityMode::Write => Err(Error::Config(format!(
                "{label} holds only spaces: unset it or give a thread id"
            ))),
            BoardIdentityMode::Read => Ok(None),
        };
    }
    if text.bytes().any(|b| b == b'@' || b.is_ascii_control()) {
        return match mode {
            BoardIdentityMode::Write => Err(Error::Config(format!(
                "{label} must not contain '@' or control characters"
            ))),
            BoardIdentityMode::Read => Ok(None),
        };
    }
    Ok(Some(text.to_owned()))
}

fn explicit_handle_input<'a>(
    settings: &'a Settings,
    options: BoardActorOptions<'a>,
) -> Option<(ExplicitSource, &'a OsStr)> {
    // Preserve explicitly passed empty flags (--as "" / --actor "") so validation rejects them
    // instead of silently falling through to another identity.
    if let Some(value) = options.as_handle {
        return Some((ExplicitSource::AsFlag, value));
    }
    if let Some(value) = options.actor_flag {
        return Some((ExplicitSource::ActorFlag, value));
    }
    settings
        .var("BEAD_ACTOR")
        .map(|value| (ExplicitSource::BeadActorEnv, value))
}

fn resolve_explicit_handle(
    source: ExplicitSource,
    raw: &OsStr,
    mode: BoardIdentityMode,
) -> Result<String, Error> {
    let source_name = match source {
        ExplicitSource::AsFlag => "--as",
        ExplicitSource::ActorFlag => "--actor",
        ExplicitSource::BeadActorEnv => "BEAD_ACTOR",
    };
    let utf8 = raw.to_str();
    if let Some(text) = utf8
        && is_valid_board_handle(text)
    {
        return Ok(text.to_owned());
    }
    if mode == BoardIdentityMode::Read && source != ExplicitSource::AsFlag {
        let lossy = raw.to_string_lossy();
        if let Some(slug) = slugify_board_handle(&lossy, MAX_HANDLE_BYTES) {
            return Ok(slug);
        }
    }
    let shown = raw.to_string_lossy();
    Err(Error::Config(format!(
        "invalid board handle {shown:?} from {source_name}; pass --as HANDLE with a valid lowercase board handle (cannot be \"all\")"
    )))
}

fn resolve_human_default_handle(
    settings: &Settings,
    options: BoardActorOptions<'_>,
) -> Result<String, Error> {
    if let Some(board_handle) = options.board_handle.filter(|h| !h.is_empty()) {
        if !is_valid_board_handle(board_handle) {
            return Err(Error::Config(format!(
                "configured per-board handle {board_handle:?} is invalid; pass --as HANDLE"
            )));
        }
        return Ok(board_handle.to_owned());
    }
    if let Some(machine_handle) = options.machine_handle.filter(|h| !h.is_empty()) {
        if !is_valid_board_handle(machine_handle) {
            return Err(Error::Config(format!(
                "configured machine handle {machine_handle:?} is invalid; pass --as HANDLE"
            )));
        }
        return Ok(machine_handle.to_owned());
    }
    if let Some(login) = settings.resolve_os_login()
        && let Some(slug) = slugify_board_handle(&login, MAX_HANDLE_BYTES)
    {
        return Ok(slug);
    }
    Err(Error::Config(
        "could not determine a board handle; pass --as HANDLE or configure a handle in the board registry"
            .to_owned(),
    ))
}

fn resolve_agent_project(
    settings: &Settings,
    explicit_project: Option<&str>,
    agent: &str,
) -> Result<Option<String>, Error> {
    settings.git.check()?;
    let max_slug = MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1));
    if let Some(explicit) = explicit_project {
        return Ok(slugify_project(explicit, max_slug));
    }
    // Agent handle derivation depends on the project slug: propagate both cancellation and
    // deadline expiry rather than silently falling back to <agent>-<store_replica>.
    try_current_project_for_agent(settings, settings.git.deadline(), Some(agent))
}

fn resolve_best_effort_project(
    settings: &Settings,
    explicit_project: Option<&str>,
    agent: Option<&str>,
) -> Result<Option<String>, Error> {
    settings.git.check_cancel()?;
    let max_slug = match agent {
        Some(agent) => MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1)),
        None => MAX_HANDLE_BYTES,
    };
    if let Some(explicit) = explicit_project {
        return Ok(slugify_project(explicit, max_slug));
    }
    match try_current_project_for_agent(settings, settings.git.deadline(), agent) {
        Ok(found) => Ok(found),
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(Error::Timeout) => Ok(None),
        Err(err) => Err(err),
    }
}
