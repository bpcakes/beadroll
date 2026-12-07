use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::recap::{Window, decode_cursor, encode_cursor};
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::Issue;
use beadroll_store::{ViewError, Workspace, load_journal, machine_aliases};
use beadroll_sync::synchronise_into;

use super::history::logged;
use super::recap::summary as event_summary;
use super::{Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, text};

const DEFAULT_BOOTSTRAP_LIMIT: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SyncBefore {
    #[default]
    Local,
    Sync,
}

pub(crate) struct DiffArgs {
    pub(crate) since: Option<OsString>,
    pub(crate) epic: Option<OsString>,
    pub(crate) sync: SyncBefore,
    pub(crate) remote: Option<OsString>,
    pub(crate) limit: Option<Int>,
    pub(crate) lookup: Lookup,
}

pub(crate) fn diff(ctx: &Context<'_>, args: &DiffArgs) -> Result<Outcome, Failure> {
    let since_str = args.since.as_deref().map(text).transpose()?;
    let frontier = since_str
        .as_deref()
        .map(|raw| decode_cursor(raw).map_err(|e| Failure::new(Code::Validation, e.to_string())))
        .transpose()?;
    let epic_ref = args.lookup.parse_optional(args.epic.as_deref())?;
    let limit = match args.limit.as_ref() {
        Some(n) if n.as_i128() < 0 => {
            return Err(Failure::new(Code::Validation, "--limit cannot be negative"));
        }
        Some(n) => Some(usize::try_from(n.as_i128()).unwrap_or(usize::MAX)),
        None => None,
    };
    let (sync_note, adopted) = if args.sync == SyncBefore::Sync {
        let (note, adopted) = sync_for_read(ctx.ws, args.remote.as_deref())?;
        (Some(note), adopted)
    } else {
        (None, None)
    };
    let active_ws = adopted.as_ref().unwrap_or(ctx.ws);
    let snapshot = Snapshot::from_journal(load_journal(active_ws)?).map_err(ViewError::KeySpace)?;
    let (result, lines) = {
        let st = snapshot.state();
        need_tracker(&st)?;
        let scope: Option<BTreeSet<EventId>> = match &epic_ref {
            Some(target) => {
                let uid = target.resolve(&st)?.uid();
                let mut set = st.descendants(uid);
                set.insert(uid);
                Some(set)
            }
            None => None,
        };
        let window = match frontier.as_deref() {
            Some(ids) => Window::After(ids),
            None => Window::All,
        };
        let recap = snapshot.recap(window);
        let next_frontier = match frontier.as_deref() {
            Some(incoming) => recap.joined(incoming),
            None => recap.frontier().to_vec(),
        };
        let next_cursor = encode_cursor(&next_frontier);
        let aliases = machine_aliases(&ctx.ws.settings);
        let mut matched: Vec<&beadroll_core::journal::Event> = recap
            .events()
            .map(|se| se.event())
            .filter(|event| in_scope(event, scope.as_ref()))
            .collect();
        let limit_mode = if frontier.is_some() {
            DiffWindow::Bounded
        } else {
            DiffWindow::Bootstrap
        };
        let omitted = apply_diff_limit(&mut matched, limit_mode, limit);
        let (events, touched, mut lines) = build_diff_output(&matched, &st, &aliases);
        if let Some(note) = &sync_note {
            lines.insert(0, Line::toned(Tone::Dim, note.clone()));
        }
        if omitted > 0 {
            lines.push(Line::toned(
                Tone::Dim,
                format!("{omitted} earlier event(s) omitted (--limit 0 shows all)"),
            ));
        }
        lines.push(Line::toned(Tone::Dim, format!("Cursor: {next_cursor}")));
        let new_conflicts: Vec<String> = touched
            .keys()
            .filter_map(|key| st.resolve(key))
            .filter(|issue| !st.disputed_fields(issue).is_empty())
            .map(|issue| issue.key().to_owned())
            .collect();
        let touched_rows: Vec<Value> = touched
            .into_iter()
            .map(|(id, (title, status, changes))| {
                Fields::new()
                    .with("id", id)
                    .with("title", title)
                    .with("status", status)
                    .with("changes", changes)
                    .into_value()
            })
            .collect();
        let result = Fields::new()
            .with_some("since", since_str)
            .with("cursor", next_cursor)
            .with("count", events.len() as i64)
            .with("omitted", omitted as i64)
            .with("events", events)
            .with("issues_touched", touched_rows)
            .with_non_empty("conflicts", new_conflicts)
            .with_some("sync_note", sync_note)
            .into_value();
        (result, lines)
    };
    let outcome = Outcome::new(result, lines).answered_from_snapshot(snapshot);
    match &adopted {
        Some(adopted) => outcome.published_itself(adopted),
        None => Ok(outcome),
    }
}

pub(crate) fn sync_for_read(
    ws: &Workspace,
    remote: Option<&OsStr>,
) -> Result<(String, Option<Workspace>), Failure> {
    let endpoint = ws.endpoint(remote)?;
    let Some(endpoint) = endpoint.filter(|ep| !ep.url.is_empty()) else {
        return Ok((
            "Sync skipped (NO_REMOTE): no coordination remote configured; showing local state"
                .to_owned(),
            None,
        ));
    };
    let (outcome, adopted) = synchronise_into(ws, &endpoint);
    match outcome {
        Ok(synced) => Ok((
            format!(
                "Synced: pulled {}, pushed {} event(s)",
                synced.pulled, synced.pushed
            ),
            adopted,
        )),
        Err(error) if is_fallback_sync_error(error.code()) => Ok((
            format!(
                "Sync skipped ({}): {error}; showing local state",
                error.code().as_str()
            ),
            adopted,
        )),
        Err(error) => Err(error.into()),
    }
}

fn is_fallback_sync_error(code: Code) -> bool {
    matches!(
        code,
        Code::NoRemote | Code::RemoteUnreachable | Code::SyncConflict
    )
}

fn in_scope(event: &beadroll_core::journal::Event, scope: Option<&BTreeSet<EventId>>) -> bool {
    let Some(scope) = scope else {
        return true;
    };
    event
        .issue()
        .and_then(EventId::parse)
        .is_some_and(|uid| scope.contains(&uid))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffWindow {
    Bounded,
    Bootstrap,
}

fn apply_diff_limit<T>(items: &mut Vec<T>, mode: DiffWindow, limit: Option<usize>) -> usize {
    let cap = match limit {
        Some(0) => return 0,
        Some(n) => n,
        None if mode == DiffWindow::Bounded => return 0,
        None => DEFAULT_BOOTSTRAP_LIMIT,
    };
    if items.len() <= cap {
        return 0;
    }
    let cut = items.len() - cap;
    items.drain(..cut);
    cut
}

type TouchedMap = BTreeMap<String, (String, String, Vec<String>)>;

fn build_diff_output(
    events: &[&beadroll_core::journal::Event],
    st: &beadroll_core::state::State,
    aliases: &BTreeMap<String, String>,
) -> (Vec<Value>, TouchedMap, Vec<Line>) {
    let mut rows = Vec::with_capacity(events.len());
    let mut touched: TouchedMap = BTreeMap::new();
    let mut lines = Vec::new();
    for event in events {
        let issue = event.issue().and_then(|uid| st.issue_named(uid));
        let title = issue.map(Issue::title).filter(|t| !t.is_empty());
        let logged = logged(event, st, aliases, title);
        let summary = event_summary(event.op(), st);
        let commit = event
            .place()
            .filter(|p| p.truthy())
            .and_then(|p| p.get("commit"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut line = logged.line;
        line.push(Tone::Plain, format!("  {summary}"));
        lines.push(line);
        if let Some(issue) = issue {
            let entry = touched.entry(issue.key().to_owned()).or_insert_with(|| {
                (
                    issue.title().to_owned(),
                    issue.status().to_owned(),
                    Vec::new(),
                )
            });
            entry.2.push(summary.clone());
        }
        rows.push(
            logged
                .entry
                .into_fields()
                .with("title", title)
                .with("summary", summary)
                .with("commit", commit)
                .into_value(),
        );
    }
    if lines.is_empty() {
        lines.push(Line::from("No new changes"));
    }
    (rows, touched, lines)
}
