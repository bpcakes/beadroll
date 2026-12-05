use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::time::Duration;

use beadroll_core::json::{self, Format, Int, Object, Value};
use beadroll_core::metadata::{Counts, Metadata};
use beadroll_core::text::shell_quote;
use beadroll_store::{
    Endpoint, Failpoints, FileMode, Fired, Memo, MetadataRead, PublicationState, RemoteSource,
    Workspace, claim_files, layout, moved_workspaces, pending_files, published_to, relative,
    relative_name, segment_files, workspaces_named, write_atomic,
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
    pub ref_name: String,
    pub sync_repo_rebuilt: Option<String>,
    pub repacked: bool,
    pub issues: usize,
    pub renamed: Vec<Value>,
    pub forked_journals: Vec<String>,
    pub confirmed: Vec<String>,
    pub waiting_events: usize,
    pub integrity: usize,
}

impl Synced {
    pub fn to_value(&self) -> Value {
        let mut out = Object::new();
        out.insert("pulled".into(), Value::from(self.pulled));
        out.insert("pushed".into(), Value::from(self.pushed));
        out.insert("attempts".into(), Value::from(i64::from(self.attempts)));
        out.insert("tip".into(), Value::from(self.tip.clone()));
        out.insert(
            "remote".into(),
            Value::from(self.remote.to_string_lossy().into_owned()),
        );
        out.insert("ref".into(), Value::from(self.ref_name.as_str()));
        if let Some(rebuilt) = &self.sync_repo_rebuilt {
            out.insert("sync_repo_rebuilt".into(), Value::from(rebuilt.as_str()));
        }
        if self.repacked {
            out.insert("repacked".into(), Value::Bool(true));
        }
        out.insert("issues".into(), Value::from(self.issues as i64));
        out.insert("renamed".into(), Value::Array(self.renamed.clone()));
        let texts = |items: &[String]| {
            Value::Array(items.iter().map(|s| Value::from(s.as_str())).collect())
        };
        out.insert("forked_journals".into(), texts(&self.forked_journals));
        out.insert("confirmed".into(), texts(&self.confirmed));
        out.insert(
            "waiting_events".into(),
            Value::from(self.waiting_events as i64),
        );
        out.insert("integrity".into(), Value::from(self.integrity as i64));
        Value::from(out)
    }
}

pub fn synchronise(ws: &Workspace, remote: &Endpoint) -> Result<Synced, Error> {
    exchange(ws, remote, SyncReport::Collect)?
        .ok_or_else(|| Error::Validation("no report".to_owned()))
}

fn exchange(
    ws: &Workspace,
    remote: &Endpoint,
    sync_report: SyncReport,
) -> Result<Option<Synced>, Error> {
    let mut link = Link::new(ws, remote)?;
    let mut baseline = RenameBaseline::for_report(sync_report);
    let mut pulled = 0;
    let mut rebuild = Rebuild::Available;
    let mut rounds = 1..=ROUNDS;
    let (attempts, published) = loop {
        let Some(attempt) = rounds.next() else {
            return Err(Error::SyncConflict(format!(
                "the remote journal kept moving; run sync again{}",
                conflict_detail(&link)
            )));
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
                    locked(ws, || link.rebuild())?;
                    if attempt < ROUNDS {
                        baseline.on_retry(ws, round.unwritten.map(|kept| kept.into_value()));
                    }
                }
                AfterError::ConsiderAdoption => {
                    drop(round.unwritten);
                    let Some(adopted) = adopt_published(ws, remote, &error)? else {
                        return Err(error);
                    };
                    return exchange(&adopted, remote, sync_report);
                }
                AfterError::Stop => return Err(error),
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
        return Ok(None);
    }
    let state = published.state.state();
    Ok(Some(Synced {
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
    }))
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

pub fn unpublished_count(ws: &Workspace) -> Result<Option<Int>, Error> {
    let endpoint = match ws.endpoint(None) {
        Ok(Some(endpoint)) if !endpoint.url.is_empty() => endpoint,
        _ => return Ok(None),
    };
    let meta = ws.metadata(MetadataRead::Lenient)?;
    unpublished_count_from(ws, &endpoint, &meta)
}

pub fn unpublished_count_from(
    ws: &Workspace,
    endpoint: &Endpoint,
    meta: &Metadata,
) -> Result<Option<Int>, Error> {
    let none = Counts::default();
    let elsewhere = meta
        .value("published_to")
        .is_some_and(|to| *to != published_to(ws, endpoint));
    let published = match meta.published() {
        Some(_) if elsewhere => &none,
        Some(published) => published,
        _ if meta.value("last_sync").is_some_and(Value::truthy) => return Ok(None),
        _ => &none,
    };
    let unreadable = |what: String| {
        Error::Store(beadroll_store::Error::io_message(format!(
            "{}: {what}; repair it, or run `bead sync`",
            ws.dir.join(layout::META).display()
        )))
    };
    let zero = Int::from(0);
    let mut count = Int::from(0);
    let segments: Vec<(PathBuf, String)> = (segment_files(ws)?.into_iter())
        .map(|path| {
            let name = relative(ws, &path);
            (path, name)
        })
        .collect();
    let names: HashSet<&str> = segments.iter().map(|(_, name)| name.as_str()).collect();
    let mut memo = Memo::load_only(ws, &|name| name.ends_with(".jsonl") && names.contains(name));
    for (path, name) in &segments {
        let lines = Int::from(memo.lines(name, path)? as i64);
        let known = published
            .count(name)
            .ok_or_else(|| unreadable(format!("the published count of {name} is not a number")))?;
        let beyond = || {
            unreadable(
                "the published counts put the unpublished count beyond what bead counts".to_owned(),
            )
        };
        let behind = lines.sub(&known).ok_or_else(beyond)?;
        count = count
            .add(if behind > zero { &behind } else { &zero })
            .ok_or_else(beyond)?;
    }
    for path in claim_files(ws)?.iter() {
        if !published.contains_key(&relative_name(ws, path)) {
            count = count.add(&Int::from(1)).ok_or_else(|| {
                unreadable(
                    "the attempt files put the unpublished count beyond what bead counts"
                        .to_owned(),
                )
            })?;
        }
    }
    Ok(Some(count))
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
    exchange(ws, remote, SyncReport::Skip).map(drop)
}

fn not_yet_published(outcome: Result<(), Error>) -> Option<String> {
    let error = outcome.err()?;
    Some(match error.os_error() {
        Some(said) => format!("recorded locally, not yet published (IO: {said})"),
        None => format!("recorded locally, not yet published ({})", error.code()),
    })
}
