mod layout;

use std::collections::BTreeMap;
use std::sync::Arc;

use beadroll_core::event::BLOCKS;
use beadroll_core::id::EventId;
use beadroll_core::journal::Event;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::op::{DepRemoval, Op};
use beadroll_core::recap::{Window, joined, unseen};
use beadroll_core::state::{Integrity, Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::time::event_time;
use beadroll_store::{
    Mark, MetadataRead, RecapCursor, Settings, Workspace, home_stores, load_journal,
    machine_aliases, view_outline,
};

use self::layout::{activity, time};
use super::history::{LogEntry, logged};
use super::{Delivered, Failure, Line, Outcome, Tone, counted, tracker_name};

pub(crate) use self::layout::Layout;

const FIRST: u64 = 86_400_000;

pub(crate) struct RecapArgs {
    pub(crate) all: bool,
    pub(crate) advance: bool,
    pub(crate) layout: Layout,
    pub(crate) now: u64,
}

pub(super) struct RecapEvent {
    pub(super) base: LogEntry,
    pub(super) machine_id: String,
    pub(super) title: Option<String>,
    pub(super) summary: String,
    pub(super) commit: Value,
}

impl From<RecapEvent> for Value {
    fn from(event: RecapEvent) -> Value {
        event
            .base
            .into_fields()
            .with("machine_id", event.machine_id)
            .with("title", event.title)
            .with("summary", event.summary)
            .with("commit", event.commit)
            .into_value()
    }
}

pub(super) struct RecapRow<'a> {
    pub(super) event: &'a Event,
    pub(super) entry: RecapEvent,
    pub(super) line: Line,
}

struct ReadableWorkspace {
    workspace: String,
    name: String,
    last_sync: Value,
    since: Option<String>,
    earlier: u64,
    events: Vec<RecapEvent>,
    pending: u64,
    integrity: Vec<Integrity>,
}

struct UnusableWorkspace {
    workspace: String,
    name: Value,
    last_sync: Value,
    error_code: &'static str,
    error_message: String,
}

enum WorkspaceRecap {
    Readable(ReadableWorkspace),
    Unusable(UnusableWorkspace),
}

impl From<WorkspaceRecap> for Value {
    fn from(recap: WorkspaceRecap) -> Value {
        match recap {
            WorkspaceRecap::Readable(ws) => Fields::new()
                .with("workspace", ws.workspace)
                .with("name", ws.name)
                .with("last_sync", ws.last_sync)
                .with("since", ws.since)
                .with("earlier", number(ws.earlier))
                .with("events", ws.events)
                .with("pending", number(ws.pending))
                .with("integrity", ws.integrity)
                .into_value(),
            WorkspaceRecap::Unusable(ws) => {
                let error = Fields::new()
                    .with("code", ws.error_code)
                    .with("message", ws.error_message)
                    .into_value();
                Fields::new()
                    .with("workspace", ws.workspace)
                    .with("name", ws.name)
                    .with("last_sync", ws.last_sync)
                    .with("error", error)
                    .into_value()
            }
        }
    }
}

struct RecapResult {
    workspaces: Vec<WorkspaceRecap>,
    advance: bool,
}

impl From<RecapResult> for Value {
    fn from(result: RecapResult) -> Value {
        Fields::new()
            .with("workspaces", result.workspaces)
            .with("advance", result.advance)
            .into_value()
    }
}

pub(crate) fn recap(settings: &Arc<Settings>, args: &RecapArgs) -> Result<Outcome, Failure> {
    let cursor = RecapCursor::read(settings)?;
    let aliases = machine_aliases(settings);
    let first = cursor.at.unwrap_or(args.now.saturating_sub(FIRST));
    let mut trackers = Vec::new();
    let mut lines = Vec::new();
    let mut marks = BTreeMap::new();
    let mut seen = false;
    for found in home_stores(settings)? {
        let part = match found {
            Ok(ws) => {
                let mark = cursor.marks.get(&ws.id);
                let window = match (args.all, mark) {
                    (true, _) => Window::All,
                    (false, Some(Mark::Shown(frontier))) => Window::After(frontier),
                    (false, Some(Mark::Owed(since))) => Window::Since(*since),
                    (false, None) => Window::Since(first),
                };
                let kept = match mark {
                    Some(Mark::Shown(frontier)) => frontier.as_slice(),
                    Some(Mark::Owed(_)) | None => &[],
                };
                let owed = owed(mark, first);
                tracker(&ws, window, kept, owed, &aliases, args.layout)
            }
            Err(unusable) => {
                let id = unusable.id.as_deref();
                let mark = id.and_then(|id| owed(cursor.marks.get(id), first));
                let mark = mark
                    .zip(id)
                    .map(|(since, id)| (id.to_owned(), Mark::Owed(since)));
                let failure = Failure::from(unusable.error);
                Part::unusable(&unusable.name, None, Value::Null, &failure, mark)
            }
        };
        trackers.push(part.workspace);
        lines.extend(part.lines);
        seen |= part.seen;
        if let Some((id, mark)) = part.mark
            && cursor.marks.get(&id) != Some(&mark)
        {
            marks.insert(id, (mark, part.placed));
        }
    }
    if trackers.is_empty() {
        lines.push("No local trackers".into());
    }
    let result = RecapResult {
        workspaces: trackers,
        advance: args.advance,
    };
    let delivered = (args.advance && (seen || !marks.is_empty())).then(|| {
        let (settings, at) = (Arc::clone(settings), seen.then_some(args.now));
        Delivered::new(move || Ok(cursor.save(&settings, marks, at)?))
    });
    Ok(Outcome::new(result, lines).once_delivered(delivered))
}

fn owed(mark: Option<&Mark>, first: u64) -> Option<u64> {
    match mark {
        Some(Mark::Shown(_)) => None,
        Some(Mark::Owed(since)) => Some(*since),
        None => Some(first),
    }
}

struct Part {
    workspace: WorkspaceRecap,
    lines: Vec<Line>,
    mark: Option<(String, Mark)>,
    placed: Vec<EventId>,
    seen: bool,
}

impl Part {
    fn unusable(
        workspace: &str,
        name: Option<Value>,
        synced: Value,
        failure: &Failure,
        mark: Option<(String, Mark)>,
    ) -> Part {
        let shown = name.as_ref().map(str_of);
        let lines = vec![
            heading(shown.as_deref(), workspace),
            Line::toned(
                Tone::Error,
                format!("  cannot be read: {}", failure.printed()),
            ),
        ];
        Part {
            workspace: WorkspaceRecap::Unusable(UnusableWorkspace {
                workspace: workspace.to_owned(),
                name: name.unwrap_or(Value::Null),
                last_sync: synced,
                error_code: failure.code.as_str(),
                error_message: failure.message.clone(),
            }),
            lines,
            mark,
            placed: Vec::new(),
            seen: false,
        }
    }
}

fn heading(name: Option<&str>, workspace: &str) -> Line {
    match name.filter(|name| *name != workspace) {
        Some(name) => Line::toned(Tone::Heading, name).with(Tone::Dim, format!(" [{workspace}]")),
        None => Line::toned(Tone::Heading, workspace),
    }
}

fn tracker(
    ws: &Workspace,
    window: Window<'_>,
    kept: &[EventId],
    owed: Option<u64>,
    aliases: &BTreeMap<String, String>,
    layout: Layout,
) -> Part {
    let meta = ws.metadata(MetadataRead::Lenient).unwrap_or_default();
    let synced = meta.value("last_sync").cloned().unwrap_or(Value::Null);
    let named = meta.value("name").filter(|name| name.truthy()).cloned();
    let read = load_journal(ws)
        .map_err(Failure::from)
        .and_then(|journal| Ok((view_outline(ws)?, journal)));
    let (st, mut journal) = match read {
        Ok(read) => read,
        Err(failure) => {
            let mark = owed.map(|since| (ws.id.clone(), Mark::Owed(since)));
            return Part::unusable(&ws.id, named, synced, &failure, mark);
        }
    };
    let name = tracker_name(&meta, &st).map_or_else(|| ws.id.clone(), |name| str_of(&name));
    let journal = journal.settled_view();
    let shown = unseen(journal, window);
    let mut rows = Vec::with_capacity(shown.events.len());
    for event in shown.events.iter().filter_map(|id| journal.event(*id)) {
        let title = (event.issue().and_then(|to| st.target(to)))
            .map(Issue::title)
            .filter(|title| !title.is_empty());
        let logged = logged(event, &st, aliases, title);
        let commit = (event.place().filter(|place| place.truthy()))
            .and_then(|place| place.get("commit"))
            .cloned()
            .unwrap_or(Value::Null);
        rows.push(RecapRow {
            event,
            entry: RecapEvent {
                base: logged.entry,
                machine_id: event.replica().to_owned(),
                title: title.map(str::to_owned),
                summary: summary(event.op(), &st),
                commit,
            },
            line: logged.line,
        });
    }
    let mut lines = opening(&name, &ws.id, &synced, window, shown.earlier, &st);
    lines.extend(activity(layout, &rows, &st));
    let since = match window {
        Window::Since(millis) => Some(event_time(millis)),
        Window::After(_) | Window::All => None,
    };
    let events: Vec<RecapEvent> = rows.into_iter().map(|row| row.entry).collect();
    let seen = !shown.events.is_empty() || shown.earlier > 0;
    let mark = match owed {
        Some(since) if !seen => Mark::Owed(since),
        _ => Mark::Shown(joined(&shown.frontier, &shown.placed, kept)),
    };
    Part {
        workspace: WorkspaceRecap::Readable(ReadableWorkspace {
            workspace: ws.id.clone(),
            name,
            last_sync: synced,
            since,
            earlier: shown.earlier,
            events,
            pending: st.pending().len() as u64,
            integrity: st.integrity().to_vec(),
        }),
        lines,
        mark: Some((ws.id.clone(), mark)),
        placed: shown.placed,
        seen,
    }
}

fn opening(
    name: &str,
    workspace: &str,
    synced: &Value,
    window: Window<'_>,
    earlier: u64,
    st: &State,
) -> Vec<Line> {
    let synced = if synced.truthy() {
        str_of(synced)
    } else {
        "never".to_owned()
    };
    let heading = heading(Some(name), workspace).with(Tone::Dim, format!("  last sync {synced}"));
    let mut lines = vec![heading];
    if let Window::Since(millis) = window {
        let earlier = match earlier {
            0 => String::new(),
            1 => "; 1 earlier event not shown (--all shows it)".to_owned(),
            n => format!("; {n} earlier events not shown (--all shows them)"),
        };
        let since = time(&event_time(millis));
        let line = format!("  first seen here: since {since}{earlier}");
        lines.push(Line::toned(Tone::Dim, line));
    }
    if !st.integrity().is_empty() {
        let problems = counted(
            st.integrity().len(),
            "integrity problem",
            "integrity problems",
        );
        lines.push(Line::toned(Tone::Warning, format!("  {problems}:")));
        let each = st
            .integrity()
            .iter()
            .map(|row| format!("    {}", problem(row)));
        lines.extend(each.map(|line| Line::toned(Tone::Warning, line)));
    }
    if !st.pending().is_empty() {
        let waiting = counted(st.pending().len(), "event", "events");
        let line = format!("  {waiting} waiting for causes not here yet: shown once they arrive");
        lines.push(Line::toned(Tone::Warning, line));
    }
    lines
}

fn problem(row: &Integrity) -> String {
    let event;
    let about = match (&row.issue, row.event) {
        (Some(issue), _) => Some(issue.as_str()),
        (None, Some(id)) => {
            event = id.to_string();
            Some(event.as_str())
        }
        (None, None) => None,
    };
    match (about, row.origin.as_deref()) {
        (Some(about), Some(origin)) => format!("{about}: {} ({origin})", row.problem),
        (Some(about), None) => format!("{about}: {}", row.problem),
        (None, Some(origin)) => format!("{origin}: {}", row.problem),
        (None, None) => row.problem.clone(),
    }
}

fn number(n: u64) -> Value {
    Value::from(i64::try_from(n).unwrap_or(i64::MAX))
}

pub(crate) fn summary(op: &Op, st: &State) -> String {
    let why = |what: &str, reason: Option<&str>| match reason.filter(|r| !r.is_empty()) {
        Some(reason) => format!("{what}: {reason}"),
        None => what.to_owned(),
    };
    match op {
        Op::Create(create) if create.imported => "create (imported)".to_owned(),
        Op::Set(fields) => {
            let fields: Vec<String> = (fields.iter())
                .map(|(field, value)| {
                    let value =
                        json::write(value, Format::SPACED).unwrap_or_else(|_| str_of(value));
                    format!("{}={value}", field.name())
                })
                .collect();
            format!("set {}", fields.join(", "))
        }
        Op::Comment { text, .. } => format!("comment: {text}"),
        Op::Claim(claim) => {
            let what = if claim.provisional() {
                "claim (provisional)"
            } else if claim.takeover_of().is_some() {
                "takeover"
            } else {
                "claim"
            };
            why(what, claim.reason.as_deref())
        }
        Op::Release(ending) | Op::Close(ending) | Op::Delete(ending) => {
            why(op.name(), ending.reason.as_deref())
        }
        Op::Reopen { reason } => why(op.name(), reason.as_deref()),
        Op::DepAdd { to, kind, .. } => {
            let kind = kind.as_deref().filter(|k| !k.is_empty()).unwrap_or(BLOCKS);
            format!("dep_add {kind} {}", st.target_key(to))
        }
        Op::DepRemove { target, kind } => {
            let shown = match target {
                DepRemoval::Key(key) => key.as_str().into(),
                DepRemoval::To(to) => st.target_key(to),
                DepRemoval::MissingTarget => "?".into(),
            };
            let kind = kind.as_deref().unwrap_or("every type");
            format!("dep_remove {kind} {shown}")
        }
        Op::LabelAdd(labels) | Op::LabelRemove(labels) | Op::LabelSet(labels) => {
            format!("{} {}", op.name(), labels.join(", "))
        }
        _ => op.name().to_owned(),
    }
}
