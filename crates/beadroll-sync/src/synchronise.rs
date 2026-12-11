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
use crate::link::{Link, MergeProgress};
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

pub(crate) fn pause(attempt: u32, failpoints: &Failpoints) {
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

pub(crate) fn refused(link: &Link<'_>) -> Error {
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
    pub ref_name: String,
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

impl From<Synced> for Value {
    fn from(synced: Synced) -> Value {
        Fields::new()
            .with("pulled", synced.pulled)
            .with("pushed", synced.pushed)
            .with("attempts", i64::from(synced.attempts))
            .with("tip", synced.tip)
            .with("remote", synced.remote.to_string_lossy().into_owned())
            .with("ref", synced.ref_name)
            .with_some("sync_repo_rebuilt", synced.sync_repo_rebuilt)
            .with_some("repacked", synced.repacked.then_some(true))
            .with("issues", synced.issues as i64)
            .with("renamed", synced.renamed)
            .with("forked_journals", synced.forked_journals)
            .with("confirmed", synced.confirmed)
            .with("waiting_events", synced.waiting_events as i64)
            .with("integrity", synced.integrity as i64)
            .with("cursor", synced.cursor)
            .into_value()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyncFailureKind {
    #[default]
    BeforeMerge,
    AfterMerge,
    PushUncertain,
}

impl SyncFailureKind {
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::PushUncertain, _) | (_, Self::PushUncertain) => Self::PushUncertain,
            (Self::AfterMerge, _) | (_, Self::AfterMerge) => Self::AfterMerge,
            (Self::BeforeMerge, Self::BeforeMerge) => Self::BeforeMerge,
        }
    }
}

#[derive(Debug)]
pub struct SyncAttempt {
    pub outcome: Result<Synced, Error>,
    pub adopted: Option<Workspace>,
    pub failure_kind: SyncFailureKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeOutcome {
    Synchronized,
    MergedPushFailed { warning: String },
    Unexchanged { warning: String },
    Skipped,
}

impl ExchangeOutcome {
    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::MergedPushFailed { warning } | Self::Unexchanged { warning } => {
                Some(warning.as_str())
            }
            Self::Synchronized | Self::Skipped => None,
        }
    }

    pub fn into_warning(self) -> Option<String> {
        match self {
            Self::MergedPushFailed { warning } | Self::Unexchanged { warning } => Some(warning),
            Self::Synchronized | Self::Skipped => None,
        }
    }

    pub fn merged_remote(&self) -> bool {
        matches!(self, Self::Synchronized | Self::MergedPushFailed { .. })
    }
}

struct ExchangeResult {
    outcome: Result<Option<Synced>, Error>,
    adopted: Option<Workspace>,
    progress: MergeProgress,
    failure_kind: SyncFailureKind,
}

impl ExchangeResult {
    fn err(error: Error, progress: MergeProgress, failure_kind: SyncFailureKind) -> Self {
        Self {
            outcome: Err(error),
            adopted: None,
            progress,
            failure_kind,
        }
    }
}

pub fn synchronise(ws: &Workspace, remote: &Endpoint) -> Result<Synced, Error> {
    synchronise_into(ws, remote).outcome
}

pub fn synchronise_into(ws: &Workspace, remote: &Endpoint) -> SyncAttempt {
    let result = exchange(ws, remote, SyncReport::Collect);
    let outcome = result
        .outcome
        .and_then(|synced| synced.ok_or_else(|| Error::Validation("no report".to_owned())));
    SyncAttempt {
        outcome,
        adopted: result.adopted,
        failure_kind: result.failure_kind,
    }
}

fn exchange(ws: &Workspace, remote: &Endpoint, sync_report: SyncReport) -> ExchangeResult {
    let mut link = match Link::new(ws, remote) {
        Ok(link) => link,
        Err(error) => {
            return ExchangeResult::err(
                error,
                MergeProgress::Untouched,
                SyncFailureKind::BeforeMerge,
            );
        }
    };
    let mut baseline = RenameBaseline::for_report(sync_report);
    let mut pulled = 0;
    let mut progress = MergeProgress::Untouched;
    let mut failure_kind = SyncFailureKind::BeforeMerge;
    let mut rebuild = Rebuild::Available;
    let mut rounds = 1..=ROUNDS;
    let (attempts, published) = loop {
        let Some(attempt) = rounds.next() else {
            return ExchangeResult::err(
                Error::SyncConflict(format!(
                    "the remote journal kept moving; run sync again{}",
                    conflict_detail(&link)
                )),
                progress,
                failure_kind,
            );
        };
        let round = sync_round(ws, &mut link, &mut baseline);
        pulled += round.pulled;
        progress = progress.merge(round.progress);
        failure_kind = failure_kind.merge(round.failure_kind);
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
                        return ExchangeResult::err(rebuild_err, progress, failure_kind);
                    }
                    if attempt < ROUNDS {
                        baseline.on_retry(ws, round.unwritten.map(|kept| kept.into_value()));
                    }
                }
                AfterError::ConsiderAdoption => {
                    drop(round.unwritten);
                    let adopted = match adopt_published(ws, remote, &error) {
                        Ok(Some(adopted)) => adopted,
                        Ok(None) => return ExchangeResult::err(error, progress, failure_kind),
                        Err(adopt_err) => {
                            return ExchangeResult::err(adopt_err, progress, failure_kind);
                        }
                    };
                    let inner = exchange(&adopted, remote, sync_report);
                    return ExchangeResult {
                        outcome: inner.outcome,
                        adopted: inner.adopted.or(Some(adopted)),
                        progress: progress.merge(inner.progress),
                        failure_kind: failure_kind.merge(inner.failure_kind),
                    };
                }
                AfterError::Stop => return ExchangeResult::err(error, progress, failure_kind),
            },
        }
    };
    finish_exchange(
        ws,
        remote,
        &link,
        &baseline,
        CompletedExchange {
            sync_report,
            pulled,
            attempts,
            published,
        },
    )
}

struct CompletedExchange {
    sync_report: SyncReport,
    pulled: i64,
    attempts: u32,
    published: round::Published,
}

fn finish_exchange(
    ws: &Workspace,
    remote: &Endpoint,
    link: &Link<'_>,
    baseline: &RenameBaseline,
    done: CompletedExchange,
) -> ExchangeResult {
    let CompletedExchange {
        sync_report,
        pulled,
        attempts,
        published,
    } = done;
    ws.settings.failpoints.hit("sync.after-round");
    let mut values = Vec::new();
    if let Some(name) = &ws.name {
        values.push(("name", Value::from(name.to_string_lossy().into_owned())));
    }
    values.push(("published", Value::from(published.counts)));
    ws.note_sync(remote, &values);
    ws.set_wrote(PublicationState::Published);
    if sync_report == SyncReport::Skip {
        return ExchangeResult {
            outcome: Ok(None),
            adopted: None,
            progress: MergeProgress::Merged,
            failure_kind: SyncFailureKind::BeforeMerge,
        };
    }
    let state = published.state.state();
    ExchangeResult {
        outcome: Ok(Some(Synced {
            pulled,
            pushed: published.pushed,
            attempts,
            tip: link.last_commit.clone(),
            remote: remote.url.clone(),
            ref_name: link.ref_name.clone(),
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
        adopted: None,
        progress: MergeProgress::Merged,
        failure_kind: SyncFailureKind::BeforeMerge,
    }
}

fn nothing_published(ws: &Workspace, remote: &Endpoint) -> Error {
    let shown = beadroll_git::display_remote_text(&remote.url);
    let sync = format!(
        "bead sync --remote {}",
        shell_quote(&beadroll_git::display_remote_text(remote.chosen()))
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

fn adopt_published(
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
    publish_exchange_at(ws, destination(ws, network_mode, remote)).into_warning()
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
    publish_exchange_at(ws, destination).into_warning()
}

pub fn publish_soon_to(ws: &Workspace, remote: &Endpoint) -> Option<String> {
    publish_exchange_to(ws, remote).into_warning()
}

pub fn publish_exchange_at(
    ws: &Workspace,
    destination: Option<Result<Endpoint, Error>>,
) -> ExchangeOutcome {
    match destination {
        None => ExchangeOutcome::Skipped,
        Some(Ok(remote)) => publish_exchange_to(ws, &remote),
        Some(Err(error)) => ExchangeOutcome::Unexchanged {
            warning: warning_for(&error),
        },
    }
}

pub fn publish_exchange_to(ws: &Workspace, remote: &Endpoint) -> ExchangeOutcome {
    if remote.url.is_empty() {
        return ExchangeOutcome::Skipped;
    }
    let result = exchange(ws, remote, SyncReport::Skip);
    match result.outcome {
        Ok(_) => ExchangeOutcome::Synchronized,
        Err(error) => {
            let warning = warning_for(&error);
            if result.progress == MergeProgress::Merged {
                ExchangeOutcome::MergedPushFailed { warning }
            } else {
                ExchangeOutcome::Unexchanged { warning }
            }
        }
    }
}

fn warning_for(error: &Error) -> String {
    match error.os_error() {
        Some(said) => format!("recorded locally, not yet published (IO: {said})"),
        None => format!("recorded locally, not yet published ({})", error.code()),
    }
}
