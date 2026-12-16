use std::ffi::OsStr;
use std::time::Duration;

use beadroll_core::json::{self, Format, Value};
use beadroll_core::recap::encode_cursor;
use beadroll_core::text::shell_quote;
use beadroll_store::{
    Endpoint, FileMode, Fired, PublicationState, RemoteSource, Settings, Workspace, claim_files,
    layout, moved_workspaces, pending_files, segment_files, workspaces_named, write_atomic,
};

use crate::error::Error;
use crate::link::{Link, MergeProgress};
use crate::tx::locked;

pub(crate) use self::renamed::RenameBaseline;
use self::report::ExchangeFacts;
pub use self::report::{ExchangeOutcome, SyncAttempt, SyncFailureKind, SyncSideEffects, Synced};
pub(crate) use self::round::Rebuild;
use self::round::{AfterError, Outcome, Remedies, sync_round};

mod renamed;
mod report;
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

pub(crate) fn pause(attempt: u32, settings: &Settings) -> Result<(), Error> {
    if attempt >= ROUNDS || settings.failpoints.hit("backoff") == Some(Fired::Skip) {
        return Ok(());
    }
    let seconds = fastrand::f64() * longest_pause(attempt);
    Ok(settings.git.sleep_for(Duration::from_secs_f64(seconds))?)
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

struct ExchangeResult {
    outcome: Result<Option<Synced>, Error>,
    adopted: Option<Workspace>,
    progress: MergeProgress,
    failure_kind: SyncFailureKind,
    side_effects: SyncSideEffects,
}

impl ExchangeResult {
    fn err(
        error: Error,
        progress: MergeProgress,
        failure_kind: SyncFailureKind,
        side_effects: SyncSideEffects,
    ) -> Self {
        Self {
            outcome: Err(error),
            adopted: None,
            progress,
            failure_kind,
            side_effects,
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
        side_effects: result.side_effects,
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
                SyncSideEffects::default(),
            );
        }
    };
    let published_to = beadroll_store::published_to(ws, remote);
    let mut baseline = RenameBaseline::for_report(sync_report);
    let mut facts = ExchangeFacts::default();
    let mut pulled = 0;
    let mut progress = MergeProgress::Untouched;
    let mut failure_kind = SyncFailureKind::BeforeMerge;
    let mut remedies = Remedies::untried();
    let mut rounds = 1..=ROUNDS;
    let fail = |error: Error,
                progress: MergeProgress,
                failure_kind: SyncFailureKind,
                facts: &ExchangeFacts| {
        ExchangeResult::err(error, progress, failure_kind, facts.side_effects(progress))
    };
    let (attempts, published) = loop {
        let Some(attempt) = rounds.next() else {
            let error = Error::SyncConflict(format!(
                "the remote journal kept moving; run sync again{}",
                conflict_detail(&link)
            ));
            return fail(error, progress, failure_kind, &facts);
        };
        let round = sync_round(ws, &mut link, &mut baseline);
        pulled += round.pulled;
        progress = progress.merge(round.progress);
        failure_kind = failure_kind.merge(round.failure_kind);
        facts.extend_forks(round.forks);
        match round.outcome {
            Ok(Outcome::Published(published)) => break (attempt, published),
            Ok(Outcome::Contended(state)) => {
                remedies.after_exchange();
                facts.keep_for_retry(ws, &mut baseline, attempt, ROUNDS, Some(state));
                if let Err(error) = pause(attempt, &ws.settings) {
                    return fail(error, progress, failure_kind, &facts);
                }
            }
            Err(error) => match remedies.after_error(&error) {
                AfterError::Rebuild => {
                    if let Err(rebuild_err) = locked(ws, || link.rebuild()) {
                        facts.record_state_opt(&baseline, round.unwritten);
                        return fail(rebuild_err, progress, failure_kind, &facts);
                    }
                    facts.keep_for_retry(ws, &mut baseline, attempt, ROUNDS, round.unwritten);
                }
                AfterError::ConsiderAdoption => {
                    facts.record_state_opt(&baseline, round.unwritten);
                    let adopted = match adopt_published(ws, remote, &error) {
                        Ok(Some(adopted)) => adopted,
                        Ok(None) => return fail(error, progress, failure_kind, &facts),
                        Err(adopt_err) => {
                            return fail(adopt_err, progress, failure_kind, &facts);
                        }
                    };
                    let inner = exchange(&adopted, remote, sync_report);
                    return ExchangeResult {
                        outcome: inner.outcome,
                        adopted: inner.adopted.or(Some(adopted)),
                        progress: progress.merge(inner.progress),
                        failure_kind: failure_kind.merge(inner.failure_kind),
                        side_effects: inner.side_effects,
                    };
                }
                AfterError::Stop => {
                    facts.record_state_opt(&baseline, round.unwritten);
                    return fail(error, progress, failure_kind, &facts);
                }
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
            published_to,
            facts,
        },
    )
}

struct CompletedExchange {
    sync_report: SyncReport,
    pulled: i64,
    attempts: u32,
    published: round::Published,
    published_to: Value,
    facts: ExchangeFacts,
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
        published_to,
        mut facts,
    } = done;
    ws.settings.failpoints.hit("sync.after-round");
    let mut values = Vec::new();
    if let Some(name) = &ws.name {
        values.push(("name", Value::from(name.to_string_lossy().into_owned())));
    }
    values.push(("published", Value::from(published.counts)));
    values.push(("published_to", published_to));
    ws.note_sync(remote, &values);
    ws.set_wrote(PublicationState::Published);
    if let Some(error) = published.interrupted {
        facts.record_state_opt(baseline, Some(published.state));
        return ExchangeResult::err(
            error,
            MergeProgress::Merged,
            SyncFailureKind::AfterMerge,
            facts.side_effects(MergeProgress::Merged),
        );
    }
    if sync_report == SyncReport::Skip {
        return ExchangeResult {
            outcome: Ok(None),
            adopted: None,
            progress: MergeProgress::Merged,
            failure_kind: SyncFailureKind::BeforeMerge,
            side_effects: SyncSideEffects::default(),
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
            forked_journals: facts.forks,
            confirmed: published.confirmed,
            waiting_events: state.pending().len(),
            integrity: state.integrity().len(),
            cursor: encode_cursor(published.state.projection().placed_heads()),
        })),
        adopted: None,
        progress: MergeProgress::Merged,
        failure_kind: SyncFailureKind::BeforeMerge,
        side_effects: SyncSideEffects::default(),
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
        || !pending_files(ws)?.is_empty()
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
    ws.endpoint(remote).map_err(Error::from).transpose()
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
