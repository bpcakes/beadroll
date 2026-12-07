use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::history::HistoryEntry;
use beadroll_core::id::EventId;
use beadroll_core::journal::{Event, SettledJournal};
use beadroll_core::json::{self, Fields, Format, Int, Object, Value};
use beadroll_core::order::causal_order;
use beadroll_core::projection::Projection;
use beadroll_core::recap::{Window, decode_cursor, unseen};
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, repr_str, str_of};
use beadroll_core::time::{event_time, parse_timestamp_nanos};
use beadroll_store::{
    FileMode, Unreadable, ViewError, claim_files, history, layout, load_journal, machine_aliases,
    projection, read_json_text, view_outline, write_atomic,
};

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

struct MachineEntry {
    machine: String,
    alias: Option<String>,
    events: i64,
    last_event: String,
}

impl From<MachineEntry> for Value {
    fn from(entry: MachineEntry) -> Value {
        Fields::new()
            .with("machine", entry.machine)
            .with("alias", entry.alias)
            .with("events", entry.events)
            .with("last_event", entry.last_event)
            .into_value()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MachineStats {
    pub(crate) events: i64,
    pub(crate) last: Option<EventId>,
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
    let filters = LogFilters {
        target: parse_log_target(args)?,
        since: parse_log_since(args.since.as_deref())?,
        actor: args
            .actor
            .as_deref()
            .map(text)
            .transpose()?
            .map(|s| s.to_lowercase()),
        ops: split_args(&args.op)
            .iter()
            .map(|item| text(item))
            .collect::<Result<Vec<_>, _>>()?,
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
    let (result, lines) = build_log_output(&history, &st, aliases, args, filters, None, None)?;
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
        let (order, _) = causal_order(settled);
        let entries: Vec<HistoryEntry> = order
            .iter()
            .filter_map(|id| settled.event(*id))
            .map(HistoryEntry::from)
            .collect();
        let after_ids = match &filters.since {
            LogSince::Cursor(frontier) => Some(
                unseen(settled, Window::After(frontier))
                    .events
                    .into_iter()
                    .collect::<HashSet<EventId>>(),
            ),
            LogSince::None | LogSince::AfterNanos(_) => None,
        };
        build_log_output(
            &entries,
            &st,
            aliases,
            args,
            filters,
            after_ids.as_ref(),
            Some(settled),
        )?
    };
    Ok(Outcome::new(Value::Array(result), lines).answered_from_snapshot(snapshot))
}

fn build_log_output(
    entries: &[HistoryEntry],
    st: &State,
    aliases: &BTreeMap<String, String>,
    args: &LogArgs,
    filters: &LogFilters,
    after_ids: Option<&HashSet<EventId>>,
    settled: Option<SettledJournal<'_>>,
) -> Result<(Vec<Value>, Vec<Line>), Failure> {
    let wanted = filters
        .target
        .as_ref()
        .map(|t| t.resolve(st).map(|i| i.uid().to_string()))
        .transpose()?;
    let since_nanos = match filters.since {
        LogSince::AfterNanos(nanos) => Some(nanos),
        LogSince::None | LogSince::Cursor(_) => None,
    };
    let mut rows: Vec<_> = entries
        .iter()
        .filter(|e| e.operation != "init")
        .filter(|e| wanted.is_none() || e.issue.as_deref() == wanted.as_deref())
        .filter(|e| after_ids.is_none_or(|ids| ids.contains(&e.id)))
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
    let mut extras = HashMap::with_capacity(rows.len());
    for row in rows {
        if let Some(event) = settled.event(row.id) {
            let commit = event
                .place()
                .filter(|p| p.truthy())
                .and_then(|p| p.get("commit"))
                .cloned()
                .unwrap_or(Value::Null);
            extras.insert(row.id, (event_summary(event.op(), st), commit));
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
    wanted
        .iter()
        .any(|op| op == &event.operation || (op == "takeover" && event.takeover_of.is_some()))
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
    let canonical = canonical_actor_label(event, &event.machine);
    let aliased = if !alias.is_empty() && !event.name.truthy() {
        canonical_actor_label(event, alias)
    } else {
        String::new()
    };
    let present = |v: &Value| match v {
        Value::Null => String::new(),
        other => str_of(other),
    };
    let agent = present(&event.agent);
    let thread = present(&event.thread);
    let name = present(&event.name);
    [
        canonical.as_str(),
        aliased.as_str(),
        event.machine.as_str(),
        alias,
        agent.as_str(),
        thread.as_str(),
        name.as_str(),
    ]
    .iter()
    .any(|part| !part.is_empty() && part.to_lowercase().contains(needle))
}

fn canonical_actor_label(event: &HistoryEntry, replica: &str) -> String {
    if event.name.truthy() {
        return str_of(&event.name);
    }
    let agent = match &event.agent {
        Value::Null => "human".to_owned(),
        other => str_of(other),
    };
    let mut label = String::with_capacity(agent.len() + replica.len() + 16);
    label.push_str(&agent);
    if event.thread.truthy() {
        label.push(':');
        label.push_str(&str_of(&event.thread));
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
    let issue = match event.issue.as_deref() {
        Some(uid) => Value::from(st.key_of(uid)),
        None => Value::Null,
    };
    let branch = event.branch.clone();
    let or = |value: &Value, default: &str| {
        if value.truthy() {
            str_of(value)
        } else {
            default.to_owned()
        }
    };
    let who = if event.name.truthy() {
        str_of(&event.name)
    } else {
        let thread: String = or(&event.thread, "-").chars().take(8).collect();
        format!("{:<6} {thread:<8}", or(&event.agent, "?"))
    };
    let op = if event.operation == "set" && !event.changed_fields.is_empty() {
        format!("set {}", event.changed_fields.join(","))
    } else if event.takeover_of.is_some() {
        "takeover".to_owned()
    } else {
        event.operation.clone()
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
    if branch.truthy() {
        line.push(Tone::Dim, format!("  ({})", str_of(&branch)));
    }
    let entry = LogEntry {
        at,
        machine: machine.to_owned(),
        agent: event.agent.clone(),
        thread: event.thread.clone(),
        name: event.name.clone(),
        op: event.operation.clone(),
        issue,
        event: event.id.to_string(),
        branch,
        takeover: event.takeover_of.clone(),
        summary: None,
        commit: None,
    };
    Logged { entry, line }
}

pub(crate) fn machines(ctx: &Context<'_>, name: Option<&OsStr>) -> Result<Outcome, Failure> {
    let projection = projection(ctx.ws)?;
    let named = name.map(alias_given).transpose()?;
    need_tracker(projection.state())?;
    let seen = machines_seen(ctx.ws, &projection)?;
    if let Some((ident, alias)) = named {
        record_alias(ctx, &ident, &alias, &seen)?;
    }
    let aliases = machine_aliases(&ctx.ws.settings);
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for (replica, stats) in &seen {
        let replica = replica.as_str();
        let last = event_time(stats.last.map_or(0, EventId::millis));
        let alias = aliases.get(replica).cloned();
        let shown = alias
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or("(unnamed)");
        lines.push(format!(
            "{replica}  {shown:<14} {:>6} events  last {}",
            stats.events,
            last.chars().take(19).collect::<String>()
        ));
        rows.push(MachineEntry {
            machine: replica.to_owned(),
            alias,
            events: stats.events,
            last_event: last,
        });
    }
    if lines.is_empty() {
        lines.push("No machines yet".to_owned());
    }
    Ok(Outcome::new(rows, lines).answered_from(projection.into_state()))
}

pub(crate) fn machines_seen(
    ws: &beadroll_store::Workspace,
    projection: &Projection,
) -> Result<BTreeMap<String, MachineStats>, Failure> {
    let mut seen: BTreeMap<String, MachineStats> = (projection.journals().into_iter())
        .map(|summary| {
            (
                summary.machine.to_owned(),
                MachineStats {
                    events: i64::from(summary.events),
                    last: summary.last,
                },
            )
        })
        .collect();
    for path in claim_files(ws)?.iter() {
        let machine = (path.strip_prefix(&ws.events_dir).ok())
            .and_then(|inside| inside.components().next())
            .and_then(|first| first.as_os_str().to_str());
        let Some(machine) = machine else { continue };
        let id = (path.file_stem().and_then(OsStr::to_str)).and_then(EventId::parse);
        let stats = seen.entry(machine.to_owned()).or_insert(MachineStats {
            events: 0,
            last: None,
        });
        stats.events += 1;
        stats.last = stats.last.max(id);
    }
    Ok(seen)
}

fn seen_machine<'s>(
    ident: &str,
    seen: &'s BTreeMap<String, MachineStats>,
) -> Result<&'s str, Failure> {
    if let Some((id, _)) = seen.get_key_value(ident) {
        return Ok(id);
    }
    let matches: Vec<&str> = (seen.keys())
        .filter(|id| !ident.is_empty() && id.starts_with(ident))
        .map(String::as_str)
        .collect();
    match matches[..] {
        [id] => Ok(id),
        [] => Err(Failure::new(
            Code::Validation,
            format!(
                "no machine {} in this tracker's journal: `bead machines` lists them",
                repr_str(ident)
            ),
        )),
        _ => Err(Failure::new(
            Code::Validation,
            format!(
                "{} names several machines: {}",
                repr_str(ident),
                matches.join(", ")
            ),
        )),
    }
}

fn alias_given(name: &OsStr) -> Result<(String, String), Failure> {
    if name.is_empty() {
        return Err(Failure::usage(
            "--name takes ID=NAME (ID= takes the name back), not nothing",
            "",
        ));
    }
    let name = text(name)?;
    let Some((ident, alias)) = name.split_once('=') else {
        return Err(Failure::usage(
            format!("--name takes ID=NAME (ID= takes the name back), not {name}"),
            "",
        ));
    };
    if ident.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "--name takes ID=NAME: give the machine's id before =; `bead machines` lists them",
        ));
    }
    Ok((ident.to_owned(), alias.to_owned()))
}

fn record_alias(
    ctx: &Context<'_>,
    ident: &str,
    alias: &str,
    seen: &BTreeMap<String, MachineStats>,
) -> Result<(), Failure> {
    let path = ctx.ws.settings.home()?.join(layout::ALIASES);
    let shown = printed_text(path.as_os_str().as_bytes());
    let cannot = |problem: &str| {
        Failure::new(
            Code::Io,
            format!("{shown} cannot be read ({problem}); repair it before adding a name"),
        )
    };
    let mut aliases = match read_json_text(&path) {
        Ok(Value::Object(aliases)) => *aliases,
        Ok(_) => {
            return Err(Failure::new(
                Code::Io,
                format!("{shown} does not hold a JSON object; repair it before adding a name"),
            ));
        }
        Err(Unreadable::Missing) => Object::new(),
        Err(Unreadable::Other(problem)) => return Err(cannot(&problem)),
    };
    let ident = if aliases.contains_key(ident) {
        ident
    } else {
        seen_machine(ident, seen)?
    };
    aliases.insert(ident.to_owned(), Value::from(alias));
    let written = json::write(&Value::from(aliases), Format::INDENTED)?;
    write_atomic(
        &path,
        written.as_bytes(),
        FileMode::Private,
        &ctx.ws.settings.failpoints,
    )?;
    Ok(())
}
