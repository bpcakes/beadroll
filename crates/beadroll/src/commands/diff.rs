use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::journal::Event;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::recap::{Window, decode_cursor, encode_cursor};
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::{Issue, Rename, State};
use beadroll_store::{ViewError, load_journal, machine_aliases};
use beadroll_sync::SyncSideEffects;

use super::history::logged;
use super::recap::summary as event_summary;
use super::sync::{ActiveWorkspace, attach_sync_side_effects, sync_for_read};
use super::{Context, Failure, Line, Lookup, Reply, Tone, need_tracker, text};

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

pub(crate) fn diff(ctx: &Context<'_>, args: &DiffArgs) -> Result<Reply, Failure> {
    let since_str = args.since.as_deref().map(text).transpose()?;
    let frontier = since_str
        .as_deref()
        .map(|raw| decode_cursor(raw).map_err(|e| Failure::new(Code::Validation, e.to_string())))
        .transpose()?;
    let epic_ref = args.lookup.parse_optional(args.epic.as_deref())?;
    let limit = args
        .limit
        .as_ref()
        .map(|n| usize::try_from(n.as_i128()).unwrap_or(usize::MAX));
    let (sync_info, active_ws) = if args.sync == SyncBefore::Sync {
        let synced = sync_for_read(ctx.ws, args.remote.as_deref())?;
        let info = DiffSync {
            note: synced.note,
            details: synced.details,
            renamed: synced.renamed,
            forked_journals: synced.forked_journals,
            integrity: synced.integrity,
            fallback_error: synced.fallback_error,
        };
        (Some(info), synced.ws)
    } else {
        (None, ActiveWorkspace::Original(ctx.ws))
    };
    let snapshot =
        Snapshot::from_journal(load_journal(active_ws.as_ref())?).map_err(ViewError::KeySpace)?;
    let (result, lines) = build_diff_response(
        &snapshot,
        &ctx.ws.settings,
        DiffRequest {
            since_str,
            frontier: frontier.as_deref(),
            epic_ref: epic_ref.as_ref(),
            limit,
            sync: sync_info,
        },
    )?;
    Ok(Reply::new(result, lines)
        .answered_from_snapshot(snapshot)
        .in_workspace(active_ws.into_adopted()))
}

struct DiffSync {
    note: String,
    details: Vec<String>,
    renamed: Vec<Rename>,
    forked_journals: Vec<String>,
    integrity: usize,
    fallback_error: Option<(Code, String)>,
}

impl DiffSync {
    fn side_effects(&self) -> SyncSideEffects {
        SyncSideEffects {
            renamed: self.renamed.clone(),
            forked_journals: self.forked_journals.clone(),
            integrity: self.integrity,
        }
    }
}

struct DiffRequest<'a> {
    since_str: Option<String>,
    frontier: Option<&'a [EventId]>,
    epic_ref: Option<&'a super::IssueRef>,
    limit: Option<usize>,
    sync: Option<DiffSync>,
}

fn build_diff_response(
    snapshot: &Snapshot,
    settings: &beadroll_store::Settings,
    req: DiffRequest<'_>,
) -> Result<(Value, Vec<Line>), Failure> {
    let st = snapshot.state();
    need_tracker(&st).map_err(|err| lookup_failure(err, req.sync.as_ref()))?;
    let epic_uid = match req.epic_ref {
        Some(target) => Some(
            target
                .resolve(&st)
                .map_err(|err| lookup_failure(err, req.sync.as_ref()))?
                .uid(),
        ),
        None => None,
    };
    let window = match req.frontier {
        Some(ids) => Window::After(ids),
        None => Window::All,
    };
    let recap = snapshot.recap(window);
    if let Some(ids) = req.frontier
        && let Err(cursor_err) = check_cursor_known(ids, recap.placed_ids())
    {
        return Err(cursor_failure(cursor_err, req.sync.as_ref()));
    }
    let next_cursor = encode_cursor(recap.frontier());
    let aliases = machine_aliases(settings);
    let mut matched: Vec<&Event> = match epic_uid {
        Some(uid) => snapshot
            .epic_events(uid, recap.event_ids())
            .map_err(ViewError::KeySpace)?
            .into_iter()
            .filter_map(|id| snapshot.event(id).map(|se| se.event()))
            .collect(),
        None => recap.events().map(|se| se.event()).collect(),
    };
    let limit_mode = if req.frontier.is_some() {
        DiffWindow::Bounded
    } else {
        DiffWindow::Bootstrap
    };
    let omitted = apply_diff_limit(&mut matched, limit_mode, req.limit);
    let (events, touched, mut lines) = build_diff_output(&matched, &st, &aliases);
    let (sync_note, sync_renamed, sync_forked, integrity_count) =
        prepend_diff_headers(&mut lines, req.sync, st.integrity().len());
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
        .with_some("since", req.since_str)
        .with("cursor", next_cursor)
        .with("count", events.len() as i64)
        .with("omitted", omitted as i64)
        .with("events", events)
        .with("issues_touched", touched_rows)
        .with_non_empty("conflicts", new_conflicts)
        .with_some("sync_note", sync_note)
        .with_non_empty("renamed", sync_renamed)
        .with_non_empty("forked_journals", sync_forked)
        .with_some(
            "integrity",
            (integrity_count > 0).then_some(integrity_count as i64),
        )
        .into_value();
    Ok((result, lines))
}

fn prepend_diff_headers(
    lines: &mut Vec<Line>,
    sync: Option<DiffSync>,
    local_integrity: usize,
) -> (Option<String>, Vec<Rename>, Vec<String>, usize) {
    match sync {
        Some(info) => {
            let integrity = info.integrity.max(local_integrity);
            let mut header = vec![Line::toned(Tone::Dim, info.note.clone())];
            for detail in info.details {
                let tone = if detail.trim_start().starts_with('!') {
                    Tone::Warning
                } else {
                    Tone::Dim
                };
                header.push(Line::toned(tone, detail));
            }
            if info.integrity == 0 && integrity > 0 {
                header.push(Line::toned(
                    Tone::Warning,
                    format!("  ! {integrity} integrity problem(s); see `bead info`"),
                ));
            }
            header.append(lines);
            *lines = header;
            (
                Some(info.note),
                info.renamed,
                info.forked_journals,
                integrity,
            )
        }
        None => {
            if local_integrity > 0 {
                lines.insert(
                    0,
                    Line::toned(
                        Tone::Warning,
                        format!("! {local_integrity} integrity problem(s); see `bead info`"),
                    ),
                );
            }
            (None, Vec::new(), Vec::new(), local_integrity)
        }
    }
}

pub(crate) fn check_cursor_known(frontier: &[EventId], placed: &[EventId]) -> Result<(), Failure> {
    let unknown: Vec<EventId> = frontier
        .iter()
        .copied()
        .filter(|id| placed.binary_search(id).is_err())
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let sample: Vec<String> = unknown.iter().take(3).map(EventId::to_string).collect();
    let suffix = if unknown.len() > sample.len() {
        format!(", +{} more", unknown.len() - sample.len())
    } else {
        String::new()
    };
    Err(Failure::new(
        Code::Validation,
        format!(
            "cursor names {} event(s) not present in this local tracker ({}{suffix})",
            unknown.len(),
            sample.join(", "),
        ),
    )
    .with_hint("run `bead sync` (or pass `--sync` to `bead diff`) before using this cursor")
    .with_details(
        Fields::new()
            .with(
                "unknown_events",
                unknown
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
            )
            .into_value(),
    ))
}

fn lookup_failure(err: Failure, sync: Option<&DiffSync>) -> Failure {
    let Some(info) = sync else {
        return err;
    };
    let side = info.side_effects();
    let wrapped = match &info.fallback_error {
        Some((code, safe_error))
            if matches!(err.code, Code::NotInitialized | Code::IssueNotFound) =>
        {
            Failure::new(
                *code,
                format!("could not sync before diff ({}): {safe_error}", err.message),
            )
        }
        _ => err,
    };
    attach_sync_side_effects(wrapped, &side)
}

fn cursor_failure(cursor_err: Failure, sync: Option<&DiffSync>) -> Failure {
    let Some(info) = sync else {
        return cursor_err;
    };
    let side = info.side_effects();
    let wrapped = match &info.fallback_error {
        Some((code, safe_error)) => {
            let mut err = Failure::new(
                *code,
                format!(
                    "could not sync to resolve cursor ({}): {safe_error}",
                    cursor_err.message
                ),
            );
            if let Some(details) = cursor_err.details().cloned() {
                err = err.with_details(details);
            }
            err
        }
        None if !info.forked_journals.is_empty() => cursor_err.with_hint(
            "sync replaced forked journal(s), removing the cursor head(s); run `bead diff` or \
             `bead prime` to obtain a fresh cursor",
        ),
        None => cursor_err.with_hint(
            "sync succeeded, so the replica that produced this cursor may not have published yet; \
             retry once it syncs",
        ),
    };
    attach_sync_side_effects(wrapped, &side)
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

pub(super) struct EventSummaries<'a> {
    state: &'a State,
    integrity: HashMap<EventId, &'a str>,
}

pub(super) struct EventSummary {
    pub(super) text: String,
    pub(super) commit: Value,
    ignored: bool,
}

impl<'a> EventSummaries<'a> {
    pub(super) fn new(state: &'a State) -> Self {
        let integrity = state
            .integrity()
            .iter()
            .filter_map(|entry| Some((entry.event?, entry.problem.as_str())))
            .collect();
        Self { state, integrity }
    }

    pub(super) fn describe(&self, event: &Event) -> EventSummary {
        let reason = self.ignored_reason(event);
        let commit = event
            .place()
            .and_then(|p| p.get("commit"))
            .cloned()
            .unwrap_or(Value::Null);
        EventSummary {
            ignored: reason.is_some(),
            text: reason.unwrap_or_else(|| event_summary(event.op(), self.state)),
            commit,
        }
    }

    fn ignored_reason(&self, event: &Event) -> Option<String> {
        if let Some(problem) = self.integrity.get(&event.id()).copied() {
            return Some(format!("ignored ({problem})"));
        }
        let hydrated = event
            .issue()
            .and_then(|target| self.state.target(target))
            .and_then(|issue| issue.hydrated().ok())?;
        if hydrated.is_stale(event.id()) {
            return Some(format!(
                "ignored (stale {}: claim was superseded)",
                event.op().name()
            ));
        }
        if let Some(lost) = hydrated
            .lost_claims()
            .iter()
            .find(|lost| lost.event == event.id())
        {
            return Some(format!("ignored (claim lost to {})", lost.held_by));
        }
        None
    }
}

fn build_diff_output(
    events: &[&Event],
    st: &State,
    aliases: &BTreeMap<String, String>,
) -> (Vec<Value>, TouchedMap, Vec<Line>) {
    let summaries = EventSummaries::new(st);
    let mut rows = Vec::with_capacity(events.len());
    let mut touched: TouchedMap = BTreeMap::new();
    let mut lines = Vec::new();
    for event in events {
        let issue = event.issue().and_then(|target| st.target(target));
        let title = issue.map(Issue::title).filter(|t| !t.is_empty());
        let logged = logged(event, st, aliases, title);
        let EventSummary {
            text: summary,
            commit,
            ignored,
        } = summaries.describe(event);
        let mut line = logged.line;
        line.push(
            if ignored { Tone::Warning } else { Tone::Plain },
            format!("  {summary}"),
        );
        lines.push(line);
        if !ignored && let Some(issue) = issue {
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
