mod globals;
mod prefixes;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::Int;
use beadroll_core::text::{json_ascii_bytes, parse_integer};
use clap::builder::TypedValueParser;
use clap::builder::styling::{AnsiColor, Styles};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command};
pub(crate) use globals::Globals;
use globals::{GLOBAL, global_arg, globals_from, scan_fallback};
use prefixes::{LongOwner, command_longs, help_arg, root_longs, unambiguous_prefixes, usage_error};

use super::layout::lay_out_lines;
use super::paint::render_all;
use super::spec::{Action, ArgSpec, COMMANDS, CommandSpec, DESCRIPTION, Kind, Nargs, Signed, find};
use crate::cli::paint::Color;
use crate::commands::{Lookup, parse_uid_os};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    None,
    Bool(bool),
    Text(OsString),
    Int(Int),
    List(Vec<OsString>),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Page {
    Top,
    Command(&'static CommandSpec),
}

#[derive(Debug)]
pub(crate) enum Parsed {
    Command(Namespace, Globals),
    Help(Page, Globals),
    Version(Globals),
    Usage(Usage, Globals),
}

impl Parsed {
    pub(crate) fn globals(&self) -> &Globals {
        match self {
            Parsed::Command(_, globals)
            | Parsed::Help(_, globals)
            | Parsed::Version(globals)
            | Parsed::Usage(_, globals) => globals,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Usage {
    pub(crate) message: Vec<u8>,
    pub(crate) usage: String,
}

#[derive(Debug)]
pub(crate) struct Namespace {
    pub(crate) spec: &'static CommandSpec,
    values: Vec<(&'static str, Value)>,
}

impl Namespace {
    fn get(&self, dest: &str) -> &Value {
        self.values
            .iter()
            .find(|(name, _)| *name == dest)
            .map_or(&Value::None, |(_, value)| value)
    }

    pub(crate) fn text(&self, dest: &str) -> Option<&OsStr> {
        match self.get(dest) {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn texts(&self, dest: &str) -> &[OsString] {
        match self.get(dest) {
            Value::List(items) => items,
            _ => &[],
        }
    }

    pub(crate) fn flag(&self, dest: &str) -> bool {
        matches!(self.get(dest), Value::Bool(true))
    }

    pub(crate) fn int(&self, dest: &str) -> Option<&Int> {
        match self.get(dest) {
            Value::Int(int) => Some(int),
            _ => None,
        }
    }

    pub(crate) fn asked(&self) -> String {
        let lookup = if self.flag("by_uid") {
            Lookup::Uid
        } else {
            Lookup::Key
        };
        let unscoped_claim_next =
            self.spec.name == "claim" && self.flag("next") && self.texts("ids").is_empty();
        let mut entries: Vec<(&str, String)> =
            vec![("command", json_ascii_bytes(self.spec.name.as_bytes()))];
        let unsigned = |dest: &str, value: &Value| {
            if dest == "by_uid" && unscoped_claim_next {
                return true;
            }
            let spec = self.spec.args.iter().find(|arg| arg.dest == dest);
            spec.is_some_and(|arg| arg.signed == Signed::Given && *value == default(arg))
        };
        entries.extend(
            (self.values.iter())
                .filter(|(dest, value)| !unsigned(dest, value))
                .map(|(dest, value)| (*dest, asked_json(dest, value, lookup))),
        );
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let members: Vec<String> = entries
            .iter()
            .map(|(dest, value)| format!("{}: {value}", json_ascii_bytes(dest.as_bytes())))
            .collect();
        format!("{{{}}}", members.join(", "))
    }
}

fn asked_json(dest: &str, value: &Value, lookup: Lookup) -> String {
    if lookup == Lookup::Uid && matches!(dest, "ids" | "parent" | "root" | "epic" | "key") {
        let normalized = |raw: &OsStr| match parse_uid_os(raw) {
            Some(uid) => json_ascii_bytes(uid.to_string().as_bytes()),
            None => json_ascii_bytes(raw.as_bytes()),
        };
        return match value {
            Value::Text(text) => normalized(text),
            Value::List(items) => {
                let items: Vec<String> = items.iter().map(|i| normalized(i)).collect();
                format!("[{}]", items.join(", "))
            }
            _ => json_of(value),
        };
    }
    json_of(value)
}

fn json_of(value: &Value) -> String {
    match value {
        Value::None => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Int(int) => int.to_string(),
        Value::Text(text) => json_ascii_bytes(text.as_bytes()),
        Value::List(items) => {
            let items: Vec<String> = items
                .iter()
                .map(|i| json_ascii_bytes(i.as_bytes()))
                .collect();
            format!("[{}]", items.join(", "))
        }
    }
}

pub(crate) fn styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Green.on_default().bold())
        .usage(AnsiColor::Green.on_default().bold())
        .literal(AnsiColor::Cyan.on_default().bold())
        .placeholder(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default().bold())
        .valid(AnsiColor::Cyan.on_default().bold())
        .invalid(AnsiColor::Yellow.on_default().bold())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Matching {
    Native,
    ExactGlobals,
}

pub(crate) fn command(width: Option<usize>) -> Command {
    build_command(width, Matching::Native)
}

fn strict_command() -> Command {
    build_command(None, Matching::ExactGlobals)
}

fn build_command(width: Option<usize>, matching: Matching) -> Command {
    let subcommands = COMMANDS
        .iter()
        .map(|spec| subcommand(spec, width, matching));
    let globals = GLOBAL.iter().copied().map(global_arg);
    let mut command = settings(Command::new("bead"), width, matching)
        .about(DESCRIPTION)
        .args(globals)
        .arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .action(ArgAction::SetTrue)
                .hide(true),
        )
        .disable_help_subcommand(true)
        .disable_version_flag(true)
        .subcommand_value_name("COMMAND")
        .subcommands(subcommands);
    if matching == Matching::ExactGlobals {
        command = command.arg(help_arg(&root_longs()));
    }
    command
}

fn settings(command: Command, width: Option<usize>, matching: Matching) -> Command {
    let command = match matching {
        Matching::Native => command.infer_long_args(true),
        Matching::ExactGlobals => command.disable_help_flag(true),
    };
    command
        .args_override_self(true)
        .styles(styles())
        .term_width(width.unwrap_or(0))
}

fn subcommand(spec: &'static CommandSpec, width: Option<usize>, matching: Matching) -> Command {
    let longs = (matching == Matching::ExactGlobals).then(|| command_longs(spec));
    let mut command = settings(Command::new(spec.name), width, matching)
        .about(spec.help)
        .args(spec.args.iter().map(|arg| argument(arg, longs.as_deref())));
    if let Some(longs) = &longs {
        command = command.arg(help_arg(longs));
    }
    let scope: Vec<&str> = spec
        .args
        .iter()
        .filter(|arg| arg.exclusive)
        .map(|arg| arg.dest)
        .collect();
    if !scope.is_empty() {
        command = command.group(ArgGroup::new("scope").args(scope).multiple(false));
    }
    if let Some(epilog) = spec.epilog {
        command = command.after_help(render_all(&lay_out_lines(epilog, width), Color::Ansi));
    }
    command
}

fn argument(spec: &ArgSpec, all_longs: Option<&[(LongOwner, &'static str)]>) -> Arg {
    let positional = spec.is_positional();
    let mut arg = Arg::new(spec.dest);
    let longs: Vec<&'static str> = spec
        .flags
        .iter()
        .filter_map(|flag| flag.strip_prefix("--"))
        .collect();
    let shorts: Vec<char> = spec
        .flags
        .iter()
        .filter(|flag| !flag.starts_with("--"))
        .filter_map(|flag| flag.strip_prefix('-')?.chars().next())
        .collect();
    if let Some((first, others)) = longs.split_first() {
        arg = arg.long(*first).visible_aliases(others.to_vec());
    }
    let mut aliases: Vec<&'static str> = spec.aliases.to_vec();
    if let Some(all_longs) = all_longs {
        aliases.extend(unambiguous_prefixes(
            LongOwner::Arg(spec.dest),
            &longs,
            all_longs,
        ));
    }
    if !aliases.is_empty() {
        arg = arg.aliases(aliases);
    }
    if let Some((first, others)) = shorts.split_first() {
        arg = arg.short(*first).visible_short_aliases(others.to_vec());
    }
    if let Some(help) = spec.help {
        arg = arg.help(help);
    }
    let name = spec
        .metavar
        .map_or_else(|| spec.dest.to_ascii_uppercase(), str::to_owned);
    if spec.nargs != Nargs::Zero {
        arg = arg.value_name(name);
    }
    arg = match (spec.action, spec.nargs) {
        (Action::StoreTrue, _) => arg.action(ArgAction::SetTrue),
        (_, Nargs::ZeroOrMore) => arg.action(ArgAction::Append).num_args(0..),
        (_, Nargs::OneOrMore) => {
            let arg = arg.action(ArgAction::Append).num_args(1..);
            match spec.scope_with {
                Some(flag) => arg.required_unless_present(flag),
                None => arg.required(true),
            }
        }
        (Action::Append | Action::Once, _) => arg.action(ArgAction::Append),
        (_, Nargs::One) if positional => arg.action(ArgAction::Set).required(true),
        _ => arg.action(ArgAction::Set),
    };
    if !positional && spec.nargs != Nargs::Zero {
        arg = arg.allow_hyphen_values(true);
    }
    match (spec.nargs, spec.kind) {
        (Nargs::Zero, _) => arg,
        (_, Kind::Int) => arg.value_parser(Integer),
        (_, Kind::Text) => arg.value_parser(clap::value_parser!(OsString)),
    }
}

#[derive(Clone, Copy, Debug)]
struct Integer;

impl TypedValueParser for Integer {
    type Value = Int;

    fn parse_ref(
        &self,
        command: &Command,
        arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<Int, clap::Error> {
        value.to_str().and_then(parse_integer).ok_or_else(|| {
            let name = arg.map_or_else(String::new, ToString::to_string);
            let message = format!(
                "invalid value '{}' for '{name}': not a whole number",
                value.to_string_lossy()
            );
            command.clone().error(ErrorKind::ValueValidation, message)
        })
    }
}

fn default(spec: &ArgSpec) -> Value {
    match (spec.action, spec.kind, spec.default) {
        (Action::StoreTrue, _, _) => Value::Bool(false),
        (_, Kind::Int, Some(number)) => parse_integer(number).map_or(Value::None, Value::Int),
        (_, _, Some(text)) => Value::Text(OsString::from(text)),
        _ => Value::None,
    }
}

pub(crate) fn parse(args: &[OsString]) -> Parsed {
    let mut root = strict_command();
    let argv: Vec<OsString> = std::iter::once(OsString::from("bead"))
        .chain(args.iter().cloned())
        .collect();
    let matches = match root.try_get_matches_from_mut(&argv) {
        Ok(matches) => matches,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            let (page, globals) = scan_fallback(args);
            return Parsed::Help(page, globals);
        }
        Err(strict_err) => {
            let (_, globals) = scan_fallback(args);
            let error = usage_error(strict_err, command(None), &argv);
            return Parsed::Usage(usage(&error, args), globals);
        }
    };
    let globals = globals_from(&matches);
    if matches.get_flag("version") {
        if matches.subcommand().is_some() {
            let error = root.error(
                ErrorKind::UnknownArgument,
                "unexpected argument '--version' found",
            );
            return Parsed::Usage(usage(&error, args), globals);
        }
        return Parsed::Version(globals);
    }
    let Some((spec, sub)) = matches
        .subcommand()
        .and_then(|(name, sub)| Some((find(name)?, sub)))
    else {
        return Parsed::Help(Page::Top, globals);
    };
    let mut values = Vec::with_capacity(spec.args.len());
    for arg in spec.args {
        match value(arg, sub) {
            Ok(value) => values.push((arg.dest, value)),
            Err(message) => {
                let error = match root.find_subcommand_mut(spec.name) {
                    Some(sub) => sub.error(ErrorKind::ArgumentConflict, message),
                    None => root.error(ErrorKind::ArgumentConflict, message),
                };
                return Parsed::Usage(usage(&error, args), globals);
            }
        }
    }
    Parsed::Command(Namespace { spec, values }, globals)
}

fn value(arg: &ArgSpec, matches: &ArgMatches) -> Result<Value, String> {
    if arg.action == Action::StoreTrue {
        return Ok(Value::Bool(matches.get_flag(arg.dest)));
    }
    if matches.value_source(arg.dest) != Some(ValueSource::CommandLine) {
        return Ok(match arg.nargs {
            Nargs::ZeroOrMore => Value::List(Vec::new()),
            _ => default(arg),
        });
    }
    if arg.kind == Kind::Int {
        return Ok(matches
            .get_one::<Int>(arg.dest)
            .cloned()
            .map_or(Value::None, Value::Int));
    }
    let given: Vec<OsString> = matches
        .get_many::<OsString>(arg.dest)
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    if let Some(flag) = arg.scope_with
        && given.len() > 1
        && matches!(matches.try_get_one::<bool>(flag), Ok(Some(true)))
    {
        return Err(format!(
            "the argument '--{flag}' cannot be used with more than one <{}>",
            arg.metavar.unwrap_or(arg.dest)
        ));
    }
    match (arg.action, arg.nargs) {
        (Action::Once, _) if given.len() > 1 => Err(format!(
            "the argument '{} <{}>' cannot be used multiple times",
            arg.flags.last().copied().unwrap_or(arg.dest),
            arg.metavar.unwrap_or(arg.dest)
        )),
        (Action::Append, _) | (_, Nargs::ZeroOrMore | Nargs::OneOrMore) => Ok(Value::List(given)),
        _ => Ok(given.into_iter().last().map_or(Value::None, Value::Text)),
    }
}

fn usage(error: &clap::Error, args: &[OsString]) -> Usage {
    let rendered = error.render().to_string();
    let rendered = rendered.trim_end();
    let body = rendered.strip_prefix("error: ").unwrap_or(rendered);
    let (said, after) = match body.find("\n\nUsage:") {
        Some(at) => (&body[..at], body[at + 2..].trim_end()),
        None => (body, ""),
    };
    let mut said_once = String::new();
    for line in said
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if !said_once.is_empty() {
            said_once.push_str(if said_once.ends_with(':') { " " } else { "; " });
        }
        said_once.push_str(line);
    }
    let said = said_once;
    let mut message = said.into_bytes();
    for arg in args.iter().filter(|arg| arg.to_str().is_none()) {
        let shown = String::from_utf8_lossy(arg.as_bytes());
        message = replaced(&message, shown.as_bytes(), arg.as_bytes());
    }
    Usage {
        message,
        usage: after.to_owned(),
    }
}

fn replaced(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(at) = rest.windows(from.len()).position(|window| window == from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests;
