mod machines;

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::history::HistoryEntry;
use beadroll_core::id::EventId;
use beadroll_core::journal::{Event, SettledJournal};
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::op::OpName;
use beadroll_core::order::causal_order;
use beadroll_core::recap::{Window, decode_cursor, unseen};
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::{State, Target};
use beadroll_core::text::{repr_str, str_of};
use beadroll_core::time::{event_time, parse_timestamp_nanos};
use beadroll_store::{ViewError, history, load_journal, machine_aliases, view_outline};

pub(crate) use self::machines::{machines, machines_seen};

use super::diff::check_cursor_known;
use super::recap::summary as event_summary;
use super::{
    Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, say_not_shown, split_args, text,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LogDetail {
    #[default]
    Compact,
    Verbose,
}

pub(crate) struct LogArgs {
    pub(crate) key: Option<OsString>,
    pub(crate) limit: Option<Int>,
    pub(crate) detail: LogDetail,
    pub(crate) since: Option<OsString>,
    pub(crate) actor: Option<OsString>,
    pub(crate) op: Vec<OsString>,
    pub(crate) lookup: Lookup,
}

pub(crate) struct LogEntry {
    pub(crate) at: String,
    pub(crate) machine: String,
    pub(crate) agent: Value,
    pub(crate) thread: Value,
    pub(crate) name: Value,
    pub(crate) op: String,
    pub(crate) issue: Value,
    pub(crate) event: String,
    pub(crate) branch: Value,
    pub(crate) takeover: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) commit: Option<Value>,
}

impl LogEntry {
    pub(crate) fn into_fields(self) -> Fields {
        Fields::new()
            .with("at", self.at)
            .with("machine", self.machine)
            .with("agent", self.agent)
            .with("thread", self.thread)
            .with("name", self.name)
            .with("op", self.op)
            .with("issue", self.issue)
            .with("event", self.event)
            .with("branch", self.branch)
            .with_some("takeover", self.takeover)
            .with_some("summary", self.summary)
            .with_some("commit", self.commit)
    }
}

impl From<LogEntry> for Value {
    fn from(entry: LogEntry) -> Value {
        entry.into_fields().into_value()
    }
}

pub(crate) struct Logged {
    pub(crate) entry: LogEntry,
    pub(crate) line: Line,
}

enum LogSince {
    None,
    Cursor(Vec<EventId>),
    AfterNanos(i128),
}

struct LogFilters {
    target: Option<super::IssueRef>,
    since: LogSince,
    actor: Option<String>,
    ops: Vec<String>,
}

pub(crate) fn log(ctx: &Context<'_>, args: &LogArgs) -> Result<Outcome, Failure> {
    let ops = parse_log_ops(&args.op)?;
    let filters = LogFilters {
        target: parse_log_target(args)?,
        since: parse_log_since(args.since.as_deref())?,
        actor: args
            .actor
            .as_deref()
            .map(text)
            .transpose()?
            .map(|s| s.to_lowercase()),
        ops,
    };
    let aliases = machine_aliases(&ctx.ws.settings);
    if args.detail == LogDetail::Compact && !matches!(filters.since, LogSince::Cursor(_)) {
        return log_compact(ctx, args, &filters, &aliases);
    }
    log_from_snapshot(ctx, args, &filters, &aliases)
}

fn log_compact(
    ctx: &Context<'_>,
    args: &LogArgs,
    filters: &LogFilters,
    aliases: &BTreeMap<String, String>,
) -> Result<Outcome, Failure> {
    let history = history(ctx.ws)?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let (result, lines) = build_log_output(&history, &st, aliases, args, filters, None)?;
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
}

fn log_from_snapshot(
    ctx: &Context<'_>,
    args: &LogArgs,
    filters: &LogFilters,
    aliases: &BTreeMap<String, String>,
) -> Result<Outcome, Failure> {
    let snapshot = Snapshot::from_journal(load_journal(ctx.ws)?).map_err(ViewError::KeySpace)?;
    let (result, lines) = {
        let st = snapshot.state();
        need_tracker(&st)?;
        let settled = snapshot.journal();
        let order: Vec<EventId> = match &filters.since {
            LogSince::Cursor(frontier) => {
                let got = unseen(settled, Window::After(frontier));
                check_cursor_known(frontier, &got.placed)?;
                got.events
            }
            LogSince::None | LogSince::AfterNanos(_) => causal_order(settled).0,
        };
        let entries: Vec<HistoryEntry> = order
            .iter()
            .filter_map(|id| settled.event(*id))
            .map(HistoryEntry::from)
            .collect();
        build_log_output(&entries, &st, aliases, args, filters, Some(settled))?
    };
    Ok(Outcome::new(Value::Array(result), lines).answered_from_snapshot(snapshot))
}

fn build_log_output(
    entries: &[HistoryEntry],
    st: &State,
    aliases: &BTreeMap<String, String>,
    args: &LogArgs,
    filters: &LogFilters,
    settled: Option<SettledJournal<'_>>,
) -> Result<(Vec<Value>, Vec<Line>), Failure> {
    let wanted = filters
        .target
        .as_ref()
        .map(|t| t.resolve(st).map(|i| Target::Id(i.uid())))
        .transpose()?;
    let since_nanos = match filters.since {
        LogSince::AfterNanos(nanos) => Some(nanos),
        LogSince::None | LogSince::Cursor(_) => None,
    };
    let mut rows: Vec<_> = entries
        .iter()
        .filter(|e| e.operation != OpName::Init)
        .filter(|e| wanted.is_none() || e.issue.as_ref() == wanted.as_ref())
        .filter(|e| since_nanos.is_none_or(|cut| i128::from(e.id.millis()) * 1_000_000 >= cut))
        .filter(|e| op_matches(e, &filters.ops))
        .filter(|e| actor_matches(e, aliases, filters.actor.as_deref()))
        .collect();
    let earlier = trim_log_rows(&mut rows, args.limit.as_ref());
    let extras = collect_verbose_extras(st, args.detail, settled, &rows);
    let (result, mut lines) = render_log_rows(&rows, st, aliases, args.detail, &extras);
    let shown = rows.len();
    let (one, many) = if shown == 0 {
        ("event", "events")
    } else {
        ("earlier event", "earlier events")
    };
    say_not_shown(&mut lines, shown, earlier, one, many);
    Ok((result, lines))
}

fn parse_log_since(raw: Option<&OsStr>) -> Result<LogSince, Failure> {
    let Some(raw) = raw else {
        return Ok(LogSince::None);
    };
    let value = text(raw)?;
    if value.starts_with("v1:") {
        let frontier =
            decode_cursor(&value).map_err(|e| Failure::new(Code::Validation, e.to_string()))?;
        return Ok(LogSince::Cursor(frontier));
    }
    let nanos = parse_timestamp_nanos(&value).ok_or_else(|| {
        Failure::new(
            Code::Validation,
            format!(
                "--since takes an ISO-8601 timestamp (e.g. 2026-10-09 or 2026-10-09T12:00:00Z) \
                 or a v1: cursor, not {}",
                repr_str(&value)
            ),
        )
    })?;
    Ok(LogSince::AfterNanos(nanos))
}

fn parse_log_ops(raw: &[OsString]) -> Result<Vec<String>, Failure> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let ops: Vec<String> = split_args(raw)
        .iter()
        .map(|item| text(item))
        .collect::<Result<_, _>>()?;
    if ops.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "--op needs at least one operation name, such as create,comment,close",
        ));
    }
    Ok(ops)
}

fn parse_log_target(args: &LogArgs) -> Result<Option<super::IssueRef>, Failure> {
    match args.key.as_deref() {
        Some(key) if args.lookup == Lookup::Key && key.is_empty() => Err(Failure::new(
            Code::Validation,
            "log takes an issue's key, or none for every event",
        )),
        Some(key) => Ok(Some(args.lookup.parse(key)?)),
        None => Ok(None),
    }
}

fn collect_verbose_extras(
    st: &State,
    detail: LogDetail,
    settled: Option<SettledJournal<'_>>,
    rows: &[&HistoryEntry],
) -> HashMap<EventId, (String, Value)> {
    let Some(settled) = settled else {
        return HashMap::new();
    };
    if detail != LogDetail::Verbose || rows.is_empty() {
        return HashMap::new();
    }
    let ignored: HashMap<EventId, &str> = st
        .integrity()
        .iter()
        .filter_map(|entry| Some((entry.event?, entry.problem.as_str())))
        .collect();
    let mut extras = HashMap::with_capacity(rows.len());
    for row in rows {
        if let Some(event) = settled.event(row.id) {
            let commit = event
                .place()
                .filter(|p| p.truthy())
                .and_then(|p| p.get("commit"))
                .cloned()
                .unwrap_or(Value::Null);
            let summary = match ignored.get(&row.id).copied() {
                Some(problem) => format!("ignored ({problem})"),
                None => event_summary(event.op(), st),
            };
            extras.insert(row.id, (summary, commit));
        }
    }
    extras
}

fn trim_log_rows(rows: &mut Vec<&HistoryEntry>, limit: Option<&Int>) -> usize {
    let limit = limit.map_or(0, Int::as_i128);
    if limit == 0 {
        return 0;
    }
    let len = rows.len() as i128;
    let start = if limit > 0 {
        (len - limit).max(0)
    } else {
        limit.saturating_neg().min(len)
    };
    let earlier = usize::try_from(start).unwrap_or(0);
    rows.drain(..earlier);
    earlier
}

fn render_log_rows(
    rows: &[&HistoryEntry],
    st: &State,
    aliases: &BTreeMap<String, String>,
    detail: LogDetail,
    extras: &HashMap<EventId, (String, Value)>,
) -> (Vec<Value>, Vec<Line>) {
    let mut result = Vec::with_capacity(rows.len());
    let mut lines = Vec::with_capacity(rows.len());
    for event in rows {
        let mut logged = logged_summary(event, st, aliases, None);
        if detail == LogDetail::Verbose
            && let Some((summary, commit)) = extras.get(&event.id)
        {
            logged.entry.summary = Some(summary.clone());
            logged.entry.commit = Some(commit.clone());
            if commit.truthy() {
                let short: String = str_of(commit).chars().take(12).collect();
                logged.line.push(Tone::Dim, format!("  {short}"));
            }
            logged.line.push(Tone::Plain, format!("  {summary}"));
        }
        lines.push(logged.line);
        result.push(Value::from(logged.entry));
    }
    if lines.is_empty() {
        lines.push("No events".into());
    }
    (result, lines)
}

fn op_matches(event: &HistoryEntry, wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    wanted.iter().any(|op| {
        op == event.operation.as_str() || (op == "takeover" && event.takeover_of.is_some())
    })
}

fn actor_matches(
    event: &HistoryEntry,
    aliases: &BTreeMap<String, String>,
    needle: Option<&str>,
) -> bool {
    let Some(needle) = needle else {
        return true;
    };
    let alias = aliases
        .get(&event.machine)
        .map(String::as_str)
        .unwrap_or_default();
    let name = event.name.as_deref().unwrap_or_default();
    let canonical = canonical_actor_label(event, &event.machine);
    let aliased = if !alias.is_empty() && name.is_empty() {
        canonical_actor_label(event, alias)
    } else {
        String::new()
    };
    let agent = event.agent.as_deref().unwrap_or_default();
    let effective_agent = if !agent.is_empty() {
        agent
    } else if name.is_empty() {
        "human"
    } else {
        ""
    };
    let thread = event.thread.as_deref().unwrap_or_default();
    let agent_thread = if !effective_agent.is_empty() && !thread.is_empty() {
        format!("{effective_agent}:{thread}")
    } else {
        String::new()
    };
    [
        canonical.as_str(),
        aliased.as_str(),
        agent_thread.as_str(),
        event.machine.as_str(),
        alias,
        effective_agent,
        thread,
        name,
    ]
    .iter()
    .any(|part| !part.is_empty() && part.to_lowercase() == needle)
}

fn canonical_actor_label(event: &HistoryEntry, replica: &str) -> String {
    if let Some(name) = event.name.as_deref().filter(|s| !s.is_empty()) {
        return name.to_owned();
    }
    let agent = event
        .agent
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("human");
    let mut label = String::with_capacity(agent.len() + replica.len() + 16);
    label.push_str(agent);
    if let Some(thread) = event.thread.as_deref().filter(|s| !s.is_empty()) {
        label.push(':');
        label.push_str(thread);
    }
    label.push('@');
    label.push_str(replica);
    label
}

pub(crate) fn logged(
    event: &Event,
    st: &State,
    aliases: &BTreeMap<String, String>,
    title: Option<&str>,
) -> Logged {
    logged_summary(&HistoryEntry::from(event), st, aliases, title)
}

fn logged_summary(
    event: &HistoryEntry,
    st: &State,
    aliases: &BTreeMap<String, String>,
    title: Option<&str>,
) -> Logged {
    let at = event_time(event.id.millis());
    let replica = event.machine.as_str();
    let machine =
        (aliases.get(replica).filter(|alias| !alias.is_empty())).map_or(replica, String::as_str);
    let issue = match event.issue.as_ref() {
        Some(to) => Value::from(st.target_key(to).into_owned()),
        None => Value::Null,
    };
    fn present(text: &Option<String>) -> Option<&str> {
        text.as_deref().filter(|s| !s.is_empty())
    }
    let who = match present(&event.name) {
        Some(name) => name.to_owned(),
        None => {
            let thread: String = present(&event.thread)
                .unwrap_or("-")
                .chars()
                .take(8)
                .collect();
            format!("{:<6} {thread:<8}", present(&event.agent).unwrap_or("?"))
        }
    };
    let op = if event.operation == OpName::Set && !event.changed_fields.is_empty() {
        let fields: Vec<&str> = event.changed_fields.iter().map(|f| f.name()).collect();
        format!("set {}", fields.join(","))
    } else if event.takeover_of.is_some() {
        "takeover".to_owned()
    } else {
        event.operation.as_str().to_owned()
    };
    let mut line = Line::new()
        .with(Tone::Dim, at.chars().take(19).collect::<String>())
        .with(Tone::Plain, format!("  {machine:<10} "))
        .with(Tone::Who, format!("{who:<15}"))
        .with(Tone::Plain, format!("  {op:<12} "))
        .with(Tone::Id, str_of(&issue));
    if let Some(title) = title {
        line.push(Tone::Plain, format!("  {title}"));
    }
    if let Some(branch) = present(&event.branch) {
        line.push(Tone::Dim, format!("  ({branch})"));
    }
    let entry = LogEntry {
        at,
        machine: machine.to_owned(),
        agent: Value::from(event.agent.as_deref()),
        thread: Value::from(event.thread.as_deref()),
        name: Value::from(event.name.as_deref()),
        op: event.operation.as_str().to_owned(),
        issue,
        event: event.id.to_string(),
        branch: Value::from(event.branch.as_deref()),
        takeover: event.takeover_of.as_ref().map(Target::to_string),
        summary: None,
        commit: None,
    };
    Logged { entry, line }
}
