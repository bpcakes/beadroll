use std::ffi::OsStr;

use beadroll_core::board::is_valid_board_handle;

use super::{BoardActorOptions, BoardIdentityMode};
use crate::error::Error;
use crate::project::{
    MAX_HANDLE_BYTES, ProjectSource, ResolvedProject, slugify_project,
    try_current_project_for_agent,
};
use crate::settings::Settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExplicitSource {
    AsFlag,
    ActorFlag,
    BeadActorEnv,
}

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

pub(super) fn explicit_handle_input<'a>(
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

pub(super) fn resolve_explicit_handle(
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

pub(super) fn resolve_human_default_handle(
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

pub(super) fn resolve_agent_project(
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

pub(super) fn resolve_best_effort_project(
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
