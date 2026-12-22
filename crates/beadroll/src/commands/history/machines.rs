use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::projection::Projection;
use beadroll_core::text::{printed_text, repr_str};
use beadroll_core::time::event_time;
use beadroll_store::{
    FileMode, Unreadable, claim_files, layout, machine_aliases, projection, read_json_text,
    write_atomic,
};

use crate::commands::stamp::to_second;
use crate::commands::{Context, Failure, Reply, need_tracker, text};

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

pub(crate) fn machines(ctx: &Context<'_>, name: Option<&OsStr>) -> Result<Reply, Failure> {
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
            to_second(&last)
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
    Ok(Reply::new(rows, lines).answered_from(projection.into_state()))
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
