use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use clap::builder::TypedValueParser;
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, Command};

use super::Page;
use crate::cli::paint::When;
use crate::cli::spec::{ArgSpec, BoardCommand, CommandId, CommandSpec, Nargs, find_in};
use crate::commands::OutputMode;

pub(in crate::cli) struct GlobalSpec {
    pub(in crate::cli) name: &'static str,
    pub(in crate::cli) metavar: Option<&'static str>,
    pub(in crate::cli) choices: Option<&'static [&'static str]>,
    pub(in crate::cli) default: Option<&'static str>,
    pub(in crate::cli) help: &'static str,
}

pub(in crate::cli) const GLOBAL: [GlobalSpec; 3] = [
    GlobalSpec {
        name: "json",
        metavar: None,
        choices: None,
        default: None,
        help: "machine output: one JSON document; an error as {\"error\": {\"code\", \
               \"message\", \"retryable\", \"hint\"}} on stderr",
    },
    GlobalSpec {
        name: "actor",
        metavar: Some("NAME"),
        choices: None,
        default: None,
        help: "the name to record and hold claims as",
    },
    GlobalSpec {
        name: "color",
        metavar: Some("WHEN"),
        choices: Some(&When::NAMES),
        default: Some("auto"),
        help: "auto (the default: on a terminal, unless NO_COLOR), always or never",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Globals {
    pub(crate) output: OutputMode,
    pub(crate) actor: Option<OsString>,
    pub(crate) color: When,
}

impl Default for Globals {
    fn default() -> Globals {
        Globals {
            output: OutputMode::Human,
            actor: None,
            color: When::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ColorWhen;

impl TypedValueParser for ColorWhen {
    type Value = When;

    fn parse_ref(
        &self,
        command: &Command,
        _arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<When, clap::Error> {
        When::named(value).ok_or_else(|| {
            let message = format!(
                "invalid value '{}' for '--color <WHEN>' [possible values: auto, always, never]",
                value.to_string_lossy()
            );
            command.clone().error(ErrorKind::ValueValidation, message)
        })
    }
}

pub(super) fn global_arg(spec: &GlobalSpec) -> Arg {
    let arg = Arg::new(spec.name)
        .long(spec.name)
        .help(spec.help)
        .global(true)
        .help_heading("Global options");
    match spec.name {
        "json" => arg.action(ArgAction::SetTrue),
        "actor" => arg
            .value_name(spec.metavar.unwrap_or("NAME"))
            .action(ArgAction::Set)
            .value_parser(clap::value_parser!(OsString)),
        "color" => arg
            .value_name(spec.metavar.unwrap_or("WHEN"))
            .action(ArgAction::Set)
            .value_parser(ColorWhen),
        _ => arg.action(ArgAction::SetTrue),
    }
}

pub(super) fn globals_from(matches: &ArgMatches) -> Globals {
    let mut chain = vec![matches];
    let mut current = matches;
    while let Some((_, sub)) = current.subcommand() {
        chain.push(sub);
        current = sub;
    }
    let output = if chain.iter().any(|m| m.get_flag("json"))
        || matches!(current.try_get_one::<bool>("stream"), Ok(Some(true)))
    {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let actor = chain
        .iter()
        .rev()
        .find_map(|m| m.get_one::<OsString>("actor"))
        .cloned();
    let color = chain
        .iter()
        .rev()
        .find_map(|m| m.get_one::<When>("color"))
        .copied()
        .unwrap_or(When::Auto);
    Globals {
        output,
        actor,
        color,
    }
}

pub(super) fn scan_fallback_in(
    commands: &'static [CommandSpec],
    args: &[OsString],
) -> (Page, Globals) {
    let mut page = Page::Top;
    let mut path: Vec<&'static CommandSpec> = Vec::new();
    let mut help_seen = false;
    let mut stream_seen = false;
    let mut globals = Globals::default();
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            break;
        }
        if let Some(next) = step_global(args, index, &mut globals) {
            index = next;
            continue;
        }
        if is_help_flag(token) {
            help_seen = true;
            index += 1;
            continue;
        }
        match path.last().copied() {
            None => {
                if token != "-V"
                    && token != "--version"
                    && !token.as_bytes().starts_with(b"-")
                    && let Some(found) = token.to_str().and_then(|name| find_in(commands, name))
                {
                    path.push(found);
                    if !help_seen {
                        page = Page::Command(path.clone());
                    }
                }
                index += 1;
            }
            Some(active) => {
                if active.id == CommandId::BoardSub(BoardCommand::Wait) && token == "--stream" {
                    stream_seen = true;
                }
                if let Some(arg) = value_arg(active, token) {
                    let consumed = consumes_next(arg, args.get(index + 1).map(OsString::as_os_str));
                    index += usize::from(consumed) + 1;
                } else if !token.as_bytes().starts_with(b"-")
                    && !active.subcommands.is_empty()
                    && let Some(child) = token
                        .to_str()
                        .and_then(|name| find_in(active.subcommands, name))
                {
                    path.push(child);
                    if !help_seen {
                        page = Page::Command(path.clone());
                    }
                    index += 1;
                } else {
                    index += 1;
                }
            }
        }
    }
    if stream_seen && !help_seen {
        globals.output = OutputMode::Json;
    }
    (page, globals)
}

fn step_global(args: &[OsString], index: usize, globals: &mut Globals) -> Option<usize> {
    let token = &args[index];
    if token == "--json" {
        globals.output = OutputMode::Json;
        return Some(index + 1);
    }
    if token == "--actor" {
        let next_is_flag = args
            .get(index + 1)
            .is_some_and(|next| next.as_bytes().starts_with(b"-"));
        let step = if next_is_flag {
            1
        } else {
            usize::from(index + 1 < args.len()) + 1
        };
        return Some(index + step);
    }
    if token.as_bytes().starts_with(b"--actor=") {
        return Some(index + 1);
    }
    if token == "--color" {
        if let Some(when) = args.get(index + 1).and_then(|v| When::named(v)) {
            globals.color = when;
            return Some(index + 2);
        }
        return Some(index + 1);
    }
    if let Some(raw) = token.as_bytes().strip_prefix(b"--color=") {
        if let Some(when) = When::named(OsStr::from_bytes(raw)) {
            globals.color = when;
        }
        return Some(index + 1);
    }
    None
}

fn is_help_flag(token: &OsStr) -> bool {
    token
        .to_str()
        .is_some_and(|text| text == "-h" || (text.len() >= 3 && "--help".starts_with(text)))
}

fn value_arg(spec: &'static CommandSpec, token: &OsStr) -> Option<&'static ArgSpec> {
    let text = token.to_str()?;
    if text.contains('=') || !text.starts_with('-') || text == "-" {
        return None;
    }
    if let Some(arg) = spec.args.iter().find(|arg| {
        arg.nargs != Nargs::Zero
            && (arg.flags.contains(&text)
                || arg
                    .aliases
                    .iter()
                    .any(|alias| text.strip_prefix("--") == Some(*alias)))
    }) {
        return Some(arg);
    }
    let prefix = text.strip_prefix("--")?;
    if prefix.is_empty() {
        return None;
    }
    let all = super::prefixes::command_longs(spec);
    if all.iter().any(|(_, existing)| *existing == prefix) {
        return None;
    }
    let mut matched: Option<&'static str> = None;
    for (owner, existing) in &all {
        if existing.starts_with(prefix) {
            match owner {
                super::prefixes::LongOwner::Arg(dest) => match matched {
                    None => matched = Some(dest),
                    Some(prev) if prev == *dest => {}
                    Some(_) => return None,
                },
                super::prefixes::LongOwner::Global(_)
                | super::prefixes::LongOwner::Help
                | super::prefixes::LongOwner::Version => return None,
            }
        }
    }
    let dest = matched?;
    spec.args
        .iter()
        .find(|arg| arg.dest == dest && arg.nargs != Nargs::Zero)
}

fn consumes_next(arg: &ArgSpec, next: Option<&OsStr>) -> bool {
    let Some(next) = next else {
        return false;
    };
    arg.allows_hyphen_values() || !next.as_bytes().starts_with(b"-")
}

#[cfg(test)]
mod tests;
