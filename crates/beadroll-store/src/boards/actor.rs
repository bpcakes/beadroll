use std::ffi::OsStr;
use std::sync::Arc;

use beadroll_core::board::{ActorMeta, BoardCaller, is_valid_board_handle};
use beadroll_core::id::ReplicaId;
use beadroll_core::text::strip;
use beadroll_git::{Cancel, Deadline, Env};

use crate::actor::{detect_harness_env, select_harness};
use crate::error::Error;
use crate::project::{
    MAX_HANDLE_BYTES, ProjectSource, ResolvedProject, slugify_project,
    try_current_project_for_agent,
};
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

#[derive(Clone, Debug)]
pub struct BoardIdentity {
    pub actor: ActorMeta,
    event_actor: ActorMeta,
    explicit_thread: Option<String>,
    pub caller: BoardCaller,
    pub project: Option<String>,
    project_source: ProjectSource,
}

impl BoardIdentity {
    /// Actor metadata stamped onto emitted journal events, including any parent-process
    /// harness discovered for an explicit-handle write without altering review tokens.
    pub fn event_actor(&self) -> &ActorMeta {
        &self.event_actor
    }

    /// Thread bound into request review scopes, including an explicit `BEAD_THREAD` override
    /// even when reads skip parent-process harness inspection.
    pub fn review_thread(&self) -> Option<&str> {
        self.actor
            .thread
            .as_deref()
            .or(self.explicit_thread.as_deref())
    }

    /// Recheck the checkout config observed during identity resolution without running Git.
    pub fn project_unchanged(&self) -> bool {
        self.project_source.unchanged()
    }
}

// Reads can reuse the same project slug without probing its source again.
impl PartialEq for BoardIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.actor == other.actor
            && self.review_thread() == other.review_thread()
            && self.caller == other.caller
            && self.project == other.project
    }
}

impl Eq for BoardIdentity {}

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

    let explicit_thread = parse_optional_thread(
        effective_settings.var("BEAD_THREAD"),
        BoardIdentityMode::Read,
        "BEAD_THREAD",
    )?;
    let explicit = explicit_handle_input(&effective_settings, options);
    if let Some((source, raw_explicit)) = explicit {
        // Keep review and request-token identity identical across reads and writes by skipping
        // `ps` for `actor`, and resolve the project before any optional write-time `ps` probe so
        // a timed-out probe cannot discard `BEAD_PROJECT` or checkout configuration.
        let (detected_agent, detected_thread) = detect_board_agent(
            &effective_settings,
            options.mode,
            HarnessProbe::Skip,
            ExplicitFallback::Allow,
            nearest,
        )?;
        let handle = resolve_explicit_handle(source, raw_explicit, options.mode)?;
        let (project, project_source) =
            resolve_best_effort_project(&effective_settings, options.explicit_project, None)?;
        let caller = BoardCaller::by_handle(handle.clone()).ok_or_else(|| {
            Error::Config(format!("invalid board handle {handle:?}; pass --as HANDLE"))
        })?;
        let actor = ActorMeta {
            name: handle.clone(),
            agent: detected_agent,
            thread: detected_thread,
            project: project.clone(),
        };
        let event_actor = if options.mode == BoardIdentityMode::Write
            && options.harness_probe == HarnessProbe::Allow
        {
            let (write_agent, write_thread) = detect_board_agent(
                &effective_settings,
                options.mode,
                HarnessProbe::Allow,
                ExplicitFallback::Allow,
                nearest,
            )?;
            ActorMeta {
                name: handle,
                agent: write_agent,
                thread: write_thread,
                project: project.clone(),
            }
        } else {
            actor.clone()
        };
        return Ok(BoardIdentity {
            actor,
            event_actor,
            explicit_thread,
            caller,
            project,
            project_source,
        });
    }

    let (detected_agent, detected_thread) = detect_board_agent(
        &effective_settings,
        options.mode,
        options.harness_probe,
        ExplicitFallback::Deny,
        nearest,
    )?;

    if let Some(agent) = detected_agent {
        return derive_agent_identity(
            &effective_settings,
            options,
            agent,
            detected_thread,
            explicit_thread,
        );
    }

    // Human caller (no BEAD_AGENT, no harness env var, and nearest_harness found no harness).
    if options.mode == BoardIdentityMode::Write && options.terminal == TerminalPresence::Headless {
        return Err(Error::HeadlessBoardWrite);
    }

    let handle = resolve_human_default_handle(&effective_settings, options)?;
    let (project, project_source) =
        resolve_best_effort_project(&effective_settings, options.explicit_project, None)?;
    let caller = BoardCaller::by_handle(handle.clone()).ok_or_else(|| {
        Error::Config(format!("invalid board handle {handle:?}; pass --as HANDLE"))
    })?;
    let actor = ActorMeta {
        name: handle,
        agent: None,
        thread: None,
        project: project.clone(),
    };
    Ok(BoardIdentity {
        event_actor: actor.clone(),
        actor,
        explicit_thread,
        caller,
        project,
        project_source,
    })
}

fn derive_agent_identity(
    settings: &Settings,
    options: BoardActorOptions<'_>,
    agent: String,
    detected_thread: Option<String>,
    explicit_thread: Option<String>,
) -> Result<BoardIdentity, Error> {
    let (project, project_source) =
        resolve_agent_project(settings, options.explicit_project, &agent)?;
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
    let actor = ActorMeta {
        name: handle,
        agent: Some(agent),
        thread: detected_thread,
        project: project.clone(),
    };
    Ok(BoardIdentity {
        event_actor: actor.clone(),
        actor,
        explicit_thread,
        caller,
        project,
        project_source,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExplicitFallback {
    Allow,
    Deny,
}

fn detect_board_agent(
    settings: &Settings,
    mode: BoardIdentityMode,
    probe: HarnessProbe,
    fallback: ExplicitFallback,
    nearest: &HarnessLookup<'_>,
) -> Result<(Option<String>, Option<String>), Error> {
    let (agent, env_thread) = if let Some(raw) = settings.var("BEAD_AGENT") {
        (validate_bead_agent(raw, mode)?, None)
    } else {
        let detected = detect_harness_env(settings);
        let nearest = if probe == HarnessProbe::Allow && detected.len() != 1 {
            match nearest(&settings.git) {
                Ok(found) => found,
                // An explicit handle is the documented escape hatch when a non-harness parent
                // command line exceeds the ps capture cap or times out.
                Err(Error::Config(_) | Error::Timeout) if fallback == ExplicitFallback::Allow => {
                    None
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let Some((agent, thread)) = select_harness(detected, nearest) else {
            return Ok((None, None));
        };
        (agent.to_owned(), thread)
    };

    let thread = match parse_optional_thread(settings.var("BEAD_THREAD"), mode, "BEAD_THREAD")? {
        Some(thread) => Some(thread),
        None => parse_optional_thread(
            env_thread.as_deref(),
            BoardIdentityMode::Read,
            "harness thread",
        )?,
    };
    Ok((Some(agent), thread))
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
) -> Result<ResolvedProject, Error> {
    settings.git.check()?;
    let max_slug = MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1));
    if let Some(explicit) = explicit_project {
        return Ok((slugify_project(explicit, max_slug), ProjectSource::Fixed));
    }
    // Agent handle derivation depends on the project slug: propagate both cancellation and
    // deadline expiry rather than silently falling back to <agent>-<store_replica>.
    try_current_project_for_agent(settings, settings.git.deadline(), Some(agent))
}

fn resolve_best_effort_project(
    settings: &Settings,
    explicit_project: Option<&str>,
    agent: Option<&str>,
) -> Result<ResolvedProject, Error> {
    settings.git.check_cancel()?;
    let max_slug = match agent {
        Some(agent) => MAX_HANDLE_BYTES.saturating_sub(agent.len().saturating_add(1)),
        None => MAX_HANDLE_BYTES,
    };
    if let Some(explicit) = explicit_project {
        return Ok((slugify_project(explicit, max_slug), ProjectSource::Fixed));
    }
    match try_current_project_for_agent(settings, settings.git.deadline(), agent) {
        Ok(found) => Ok(found),
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(Error::Timeout) => Ok((None, ProjectSource::Unavailable)),
        Err(err) => Err(err),
    }
}
