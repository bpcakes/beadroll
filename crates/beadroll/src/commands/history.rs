use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::history::HistoryEntry;
use beadroll_core::id::EventId;
use beadroll_core::journal::Event;
use beadroll_core::json::{self, Fields, Format, Int, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::projection::Projection;
use beadroll_core::state::{State, Target};
use beadroll_core::text::{printed_text, repr_str, str_of};
use beadroll_core::time::event_time;
use beadroll_store::{
    FileMode, Unreadable, claim_files, history, layout, machine_aliases, projection,
    read_json_text, view_outline, write_atomic,
};

use super::{Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, say_not_shown, text};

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

pub(crate) fn log(
    ctx: &Context<'_>,
    key: Option<&OsStr>,
    limit: Option<&Int>,
    lookup: Lookup,
) -> Result<Outcome, Failure> {
    let target = match key {
        Some(key) if lookup == Lookup::Key && key.is_empty() => {
            return Err(Failure::new(
                Code::Validation,
                "log takes an issue's key, or none for every event",
            ));
        }
        Some(key) => Some(lookup.parse(key)?),
        None => None,
    };
    let history = history(ctx.ws)?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let aliases = machine_aliases(&ctx.ws.settings);
    let wanted = match &target {
        Some(target) => Some(Target::Id(target.resolve(&st)?.uid())),
        None => None,
    };
    let mut rows: Vec<_> = history
        .iter()
        .filter(|e| e.operation != OpName::Init)
        .filter(|e| wanted.is_none() || e.issue.as_ref() == wanted.as_ref())
        .collect();
    let limit = limit.map_or(0, Int::as_i128);
    let mut earlier = 0;
    if limit != 0 {
        let len = rows.len() as i128;
        let start = if limit > 0 {
            (len - limit).max(0)
        } else {
            limit.saturating_neg().min(len)
        };
        earlier = usize::try_from(start).unwrap_or(0);
        rows.drain(..earlier);
    }
    let mut result = Vec::with_capacity(rows.len());
    let mut lines = Vec::with_capacity(rows.len());
    let shown = rows.len();
    for event in rows {
        let logged = logged_summary(event, &st, &aliases, None);
        lines.push(logged.line);
        result.push(Value::from(logged.entry));
    }
    if lines.is_empty() {
        lines.push("No events".into());
    }
    let (one, many) = if shown == 0 {
        ("event", "events")
    } else {
        ("earlier event", "earlier events")
    };
    say_not_shown(&mut lines, shown, earlier, one, many);
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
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
