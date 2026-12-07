use std::ffi::{OsStr, OsString};
use std::time::Duration;

use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::recap::encode_cursor;
use beadroll_core::state::Rename;
use beadroll_core::text::shell_quote;
use beadroll_store::{
    Endpoint, Failpoints, FileMode, Fired, PublicationState, RemoteSource, Workspace, claim_files,
    layout, moved_workspaces, pending_files, segment_files, workspaces_named, write_atomic,
};

use crate::error::Error;
use crate::link::Link;
use crate::tx::locked;

pub(crate) use self::renamed::RenameBaseline;
pub(crate) use self::round::Rebuild;
use self::round::{AfterError, Outcome, sync_round};

mod renamed;
mod round;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkMode {
    #[default]
    Online,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncReport {
    Skip,
    Collect,
}

pub const ROUNDS: u32 = 24;

const LONGEST_PAUSE: f64 = 2.0;

pub fn pause(attempt: u32, failpoints: &Failpoints) {
    if attempt >= ROUNDS {
        return;
    }
    if failpoints.hit("backoff") == Some(Fired::Skip) {
        return;
    }
    let seconds = fastrand::f64() * longest_pause(attempt);
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

fn longest_pause(attempt: u32) -> f64 {
    let doubled = f64::from(1u32 << attempt.saturating_sub(1).min(8));
    (0.1 * doubled).min(LONGEST_PAUSE)
}

#[cfg(test)]
mod tests;

pub(crate) fn conflict_detail(link: &Link<'_>) -> String {
    if link.last_error.contains("[remote rejected]") {
        format!(" (the remote last answered: {})", link.last_error)
    } else {
        String::new()
    }
}

pub fn refused(link: &Link<'_>) -> Error {
    Error::RemoteRefused(format!(
        "the remote refuses bead's update of {}; nothing was lost, and retrying will not help \
         until the remote allows it: {}",
        link.ref_name, link.last_error
    ))
}

pub(crate) fn refused_attempt(link: &Link<'_>) -> Error {
    Error::RemoteRefused(format!(
        "the remote refuses bead's update of {}, so this command was not recorded, nor the edits \
         made with it: run it again once the remote allows it: {}",
        link.ref_name, link.last_error
    ))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Synced {
    pub pulled: i64,
    pub pushed: i64,
    pub attempts: u32,
    pub tip: Option<String>,
    pub remote: OsString,
    pub sync_repo_rebuilt: Option<String>,
    pub repacked: bool,
    pub issues: usize,
    pub renamed: Vec<Rename>,
    pub forked_journals: Vec<String>,
    pub confirmed: Vec<String>,
    pub waiting_events: usize,
    pub integrity: usize,
    pub cursor: String,
}

impl Synced {
    pub fn into_value(self) -> Value {
        Fields::new()
            .with("pulled", self.pulled)
            .with("pushed", self.pushed)
            .with("attempts", i64::from(self.attempts))
            .with("tip", self.tip)
            .with("remote", self.remote.to_string_lossy().into_owned())
            .with_some("sync_repo_rebuilt", self.sync_repo_rebuilt)
            .with_some("repacked", self.repacked.then_some(true))
            .with("issues", self.issues as i64)
            .with("renamed", self.renamed)
            .with("forked_journals", self.forked_journals)
            .with("confirmed", self.confirmed)
            .with("waiting_events", self.waiting_events as i64)
            .with("integrity", self.integrity as i64)
            .with("cursor", self.cursor)
            .into_value()
    }
}

impl From<Synced> for Value {
    fn from(synced: Synced) -> Value {
        synced.into_value()
    }
}

pub fn synchronise(ws: &Workspace, remote: &Endpoint) -> Result<Synced, Error> {
    synchronise_into(ws, remote).0
}

pub fn synchronise_into(
    ws: &Workspace,
    remote: &Endpoint,
) -> (Result<Synced, Error>, Option<Workspace>) {
    let (outcome, adopted) = exchange(ws, remote, SyncReport::Collect);
    let result =
        outcome.and_then(|synced| synced.ok_or_else(|| Error::Validation("no report".to_owned())));
    (result, adopted)
}

fn exchange(
    ws: &Workspace,
    remote: &Endpoint,
    sync_report: SyncReport,
) -> (Result<Option<Synced>, Error>, Option<Workspace>) {
    let mut link = match Link::new(ws, remote) {
        Ok(link) => link,
        Err(error) => return (Err(error), None),
    };
    let mut baseline = RenameBaseline::for_report(sync_report);
    let mut pulled = 0;
    let mut rebuild = Rebuild::Available;
    let mut rounds = 1..=ROUNDS;
    let (attempts, published) = loop {
        let Some(attempt) = rounds.next() else {
            return (
                Err(Error::SyncConflict(format!(
                    "the remote journal kept moving; run sync again{}",
                    conflict_detail(&link)
                ))),
                None,
            );
        };
        let round = sync_round(ws, &mut link, &mut baseline);
        pulled += round.pulled;
        match round.outcome {
            Ok(Outcome::Published(published)) => break (attempt, published),
            Ok(Outcome::Contended(state)) => {
                if attempt < ROUNDS {
                    baseline.on_retry(ws, Some(state.into_value()));
                    pause(attempt, &ws.settings.failpoints);
                }
            }
            Err(error) => match rebuild.after_error(attempt, &error) {
                AfterError::Rebuild => {
                    if let Err(rebuild_err) = locked(ws, || link.rebuild()) {
                        return (Err(rebuild_err), None);
                    }
                    if attempt < ROUNDS {
                        baseline.on_retry(ws, round.unwritten.map(|kept| kept.into_value()));
                    }
                }
                AfterError::ConsiderAdoption => {
                    drop(round.unwritten);
                    let adopted = match adopt_published(ws, remote, &error) {
                        Ok(Some(adopted)) => adopted,
                        Ok(None) => return (Err(error), None),
                        Err(adopt_err) => return (Err(adopt_err), None),
                    };
                    let (outcome, inner) = exchange(&adopted, remote, sync_report);
                    return (outcome, inner.or(Some(adopted)));
                }
                AfterError::Stop => return (Err(error), None),
            },
        }
    };
    ws.settings.failpoints.hit("sync.after-round");
    let mut values = Vec::new();
    if let Some(name) = &ws.name {
        values.push(("name", Value::from(name.to_string_lossy().into_owned())));
    }
    values.push(("published", Value::from(published.counts)));
    ws.note_sync(remote, &values);
    ws.set_wrote(PublicationState::Published);
    if sync_report == SyncReport::Skip {
        return (Ok(None), None);
    }
    let state = published.state.state();
    (
        Ok(Some(Synced {
            pulled,
            pushed: published.pushed,
            attempts,
            tip: link.last_commit.clone(),
            remote: remote.url.clone(),
            sync_repo_rebuilt: link.rebuilt.clone(),
            repacked: published.repacked,
            issues: state.issues().count(),
            renamed: baseline.renamed(state),
            forked_journals: published.forks,
            confirmed: published.confirmed,
            waiting_events: state.pending().len(),
            integrity: state.integrity().len(),
            cursor: encode_cursor(published.state.projection().placed_heads()),
        })),
        None,
    )
}

fn nothing_published(ws: &Workspace, remote: &Endpoint) -> Error {
    let shown = remote.url.to_string_lossy();
    let sync = format!(
        "bead sync --remote {}",
        shell_quote(&remote.chosen().to_string_lossy())
    );
    let mut message = format!(
        "no tracker here and none published on {shown}: run `bead init` to start one. If this \
         repository moved and its tracker stayed behind, publish it here from a machine that has \
         it: `BEAD_WORKSPACE=ID {sync}`, ID as that machine's `bead info` shows it"
    );
    let named = match &ws.name {
        Some(name) => workspaces_named(&ws.settings, name, &ws.id).unwrap_or_default(),
        None => Vec::new(),
    };
    if !named.is_empty() {
        let commands: Vec<String> = named
            .iter()
            .map(|id| format!("`BEAD_WORKSPACE={id} {sync}`"))
            .collect();
        let name = ws.name.as_deref().unwrap_or_default().to_string_lossy();
        message.push_str(&format!(
            "; this machine has a tracker named {name}: {}",
            commands.join(" or ")
        ));
    }
    Error::NotInitialized(message)
}

pub fn adopt_published(
    ws: &Workspace,
    remote: &Endpoint,
    error: &Error,
) -> Result<Option<Workspace>, Error> {
    let Error::WorkspaceMismatch {
        found: Value::Str(found),
        ..
    } = error
    else {
        return Ok(None);
    };
    let Some(derived) = &ws.derived else {
        return Ok(None);
    };
    if ws.id != *derived {
        return Ok(None);
    }
    let origin = match &remote.name {
        Some(name) => name == "origin",
        None => ws.is_origin_url(&remote.url, RemoteSource::Remembered),
    };
    if !origin {
        return Ok(None);
    }
    if !segment_files(ws)?.is_empty()
        || !claim_files(ws)?.is_empty()
        || !pending_files(ws).is_empty()
    {
        return Ok(None);
    }
    let Ok(mut adopted) = Workspace::new(
        std::sync::Arc::clone(&ws.settings),
        found,
        ws.name.clone(),
        ws.origin.clone(),
        ws.config.clone(),
    ) else {
        return Ok(None);
    };
    adopted.derived = Some(derived.clone());
    adopted.origin_push = ws.origin_push;
    let mut moved = moved_workspaces(&ws.settings)?;
    moved.insert(derived.clone(), Value::from(found.as_str()));
    let text = json::write(&Value::from(moved), Format::INDENTED)?;
    write_atomic(
        &ws.settings.home()?.join(layout::MOVED),
        text.as_bytes(),
        FileMode::Private,
        &ws.settings.failpoints,
    )?;
    Ok(Some(adopted))
}

pub fn publish_soon(
    ws: &Workspace,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
) -> Option<String> {
    publish_soon_at(ws, destination(ws, network_mode, remote))
}

pub fn destination(
    ws: &Workspace,
    network: NetworkMode,
    remote: Option<&OsStr>,
) -> Option<Result<Endpoint, Error>> {
    if network == NetworkMode::Offline {
        return None;
    }
    match ws.endpoint(remote) {
        Ok(Some(remote)) if !remote.url.is_empty() => Some(Ok(remote)),
        Ok(_) => None,
        Err(error) => Some(Err(error.into())),
    }
}

pub fn publish_soon_at(
    ws: &Workspace,
    destination: Option<Result<Endpoint, Error>>,
) -> Option<String> {
    let outcome = match destination {
        None => Ok(()),
        Some(Ok(remote)) => publish_to(ws, &remote),
        Some(Err(error)) => Err(error),
    };
    not_yet_published(outcome)
}

pub fn publish_soon_to(ws: &Workspace, remote: &Endpoint) -> Option<String> {
    not_yet_published(publish_to(ws, remote))
}

fn publish_to(ws: &Workspace, remote: &Endpoint) -> Result<(), Error> {
    if remote.url.is_empty() {
        return Ok(());
    }
    exchange(ws, remote, SyncReport::Skip).0.map(drop)
}

fn not_yet_published(outcome: Result<(), Error>) -> Option<String> {
    let error = outcome.err()?;
    Some(match error.os_error() {
        Some(said) => format!("recorded locally, not yet published (IO: {said})"),
        None => format!("recorded locally, not yet published ({})", error.code()),
    })
}
