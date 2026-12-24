mod globals;
mod prefixes;
mod receipt;
mod synonyms;

use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::Int;
use beadroll_core::text::parse_integer;
use clap::builder::TypedValueParser;
use clap::builder::styling::{AnsiColor, Styles};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command};
pub(super) use globals::GLOBAL;
pub(crate) use globals::Globals;
use globals::{global_arg, globals_from, scan_fallback_in};
pub(super) use prefixes::find_subcommand_mut_path;
use prefixes::{
    LongOwner, command_longs, help_arg, help_asked_beneath, root_longs, unambiguous_prefixes,
    usage, usage_error,
};

use super::layout::lay_out_lines;
use super::paint::{Color, render_all};
use super::spec::{
    Action, ArgSpec, ArgValue, BareAction, COMMANDS, CommandId, CommandSpec, DESCRIPTION, Nargs,
    Required, find_in,
};
use crate::commands::Failure;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    None,
    Bool(bool),
    Text(OsString),
    Int(Int),
    List(Vec<OsString>),
}

#[derive(Clone, Debug)]
pub(crate) enum Page {
    Top,
    Command(Vec<&'static CommandSpec>),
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
    pub(crate) path: Vec<&'static CommandSpec>,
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

    pub(crate) fn validate_bounds(&self) -> Result<(), Failure> {
        for arg in self.spec.args {
            if let ArgValue::Int { min, max } = arg.value
                && let Some(given) = self.int(arg.dest)
            {
                let below = min.is_some_and(|lo| given.as_i128() < i128::from(lo));
                let above = max.is_some_and(|hi| given.as_i128() > i128::from(hi));
                if below || above {
                    let flag = arg.primary_flag();
                    let message = match (min, max) {
                        (Some(lo), Some(hi)) => format!("{flag} must be between {lo} and {hi}"),
                        (Some(0), None) => format!("{flag} cannot be negative"),
                        (Some(lo), None) => format!("{flag} must be at least {lo}"),
                        (None, Some(hi)) => format!("{flag} must be at most {hi}"),
                        (None, None) => unreachable!(),
                    };
                    return Err(Failure::new(Code::Validation, message));
                }
            }
        }
        Ok(())
    }
}

fn styles() -> Styles {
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

#[cfg(test)]
pub(crate) fn command(width: Option<usize>) -> Command {
    command_from(&COMMANDS, width)
}

pub(super) fn command_from(commands: &'static [CommandSpec], width: Option<usize>) -> Command {
    build_command_from(commands, width, Matching::Native)
}

fn strict_command_from(commands: &'static [CommandSpec]) -> Command {
    build_command_from(commands, None, Matching::ExactGlobals)
}

fn build_command_from(
    commands: &'static [CommandSpec],
    width: Option<usize>,
    matching: Matching,
) -> Command {
    let subcommands = commands
        .iter()
        .map(|spec| subcommand(spec, width, matching));
    let globals = GLOBAL.iter().map(global_arg);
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
    let mut command = settings(Command::new(spec.id.as_str()), width, matching)
        .about(spec.help)
        .args(
            spec.args
                .iter()
                .map(|arg| argument(spec, arg, longs.as_deref())),
        );
    if let Some(usage) = spec.usage {
        command = command.override_usage(usage);
    }
    if !spec.aliases.is_empty() {
        command = command.visible_aliases(spec.aliases.to_vec());
    }
    if !spec.subcommands.is_empty() {
        command = command
            .disable_help_subcommand(true)
            .subcommand_value_name("COMMAND")
            .subcommands(
                spec.subcommands
                    .iter()
                    .map(|child| subcommand(child, width, matching)),
            );
    }
    if let Some(longs) = &longs {
        command = command.arg(help_arg(longs));
    }
    let mut groups: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    for arg in spec.args {
        if let Some(group) = arg.exclusive_group {
            if let Some((_, members)) = groups.iter_mut().find(|(name, _)| *name == group) {
                members.push(arg.dest);
            } else {
                groups.push((group, vec![arg.dest]));
            }
        }
    }
    for (group, members) in groups {
        let mut arg_group = ArgGroup::new(group).args(members).multiple(false);
        if spec.required_groups.contains(&group) {
            arg_group = arg_group.required(true);
        }
        command = command.group(arg_group);
    }
    if let Some(epilog) = spec.epilog {
        command = command.after_help(render_all(&lay_out_lines(epilog, width), Color::Ansi));
    }
    command
}

fn argument(
    command: &CommandSpec,
    spec: &ArgSpec,
    all_longs: Option<&[(LongOwner, &'static str)]>,
) -> Arg {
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
        arg = match (command.id, spec.default) {
            (CommandId::BoardSub(_), Some(default)) => {
                arg.help(format!("{help} [default: {default}]"))
            }
            _ => arg.help(help),
        };
    }
    arg = apply_relations(arg, command, spec);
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
                None if spec.exclusive_group.is_none() => arg.required(true),
                None => arg,
            }
        }
        (Action::Append | Action::Once, _) => arg.action(ArgAction::Append),
        (_, Nargs::One) if positional && spec.exclusive_group.is_none() => {
            arg.action(ArgAction::Set).required(true)
        }
        _ => arg.action(ArgAction::Set),
    };
    if spec.required == Required::ByParser {
        arg = arg.required(true);
    }
    if spec.allows_hyphen_values() {
        arg = arg.allow_hyphen_values(true);
    } else if spec.is_int() {
        arg = arg.allow_negative_numbers(true);
    }
    match spec.value {
        ArgValue::Flag => arg,
        ArgValue::Int { .. } => arg.value_parser(Integer),
        ArgValue::Text | ArgValue::IssueRef | ArgValue::FieldList | ArgValue::Choice(_) => {
            arg.value_parser(clap::value_parser!(OsString))
        }
    }
}

fn apply_relations(mut arg: Arg, command: &CommandSpec, spec: &ArgSpec) -> Arg {
    if let Some(required) = spec.requires {
        arg = arg.requires(required);
        if let Some(group) = command
            .args
            .iter()
            .find(|other| other.dest == required)
            .and_then(|other| other.exclusive_group)
        {
            for other in command.args {
                if other.exclusive_group == Some(group) && other.dest != required {
                    arg = arg.conflicts_with(other.dest);
                }
            }
        }
    }
    if !spec.conflicts_with.is_empty() {
        arg = arg.conflicts_with_all(spec.conflicts_with);
    }
    arg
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

pub(super) fn default_json(spec: &ArgSpec) -> Option<beadroll_core::json::Value> {
    match default(spec) {
        Value::Bool(flag) => Some(beadroll_core::json::Value::Bool(flag)),
        Value::Int(int) => Some(beadroll_core::json::Value::Int(int)),
        Value::Text(text) => Some(beadroll_core::json::Value::from(
            text.to_string_lossy().into_owned(),
        )),
        Value::None | Value::List(_) => None,
    }
}

fn default(spec: &ArgSpec) -> Value {
    match (spec.value, spec.default) {
        (ArgValue::Flag, _) => Value::Bool(false),
        (ArgValue::Int { .. }, Some(number)) => {
            parse_integer(number).map_or(Value::None, Value::Int)
        }
        (_, Some(text)) => Value::Text(OsString::from(text)),
        _ => Value::None,
    }
}

pub(crate) fn parse(args: &[OsString]) -> Parsed {
    parse_with(&COMMANDS, args)
}

pub(super) fn parse_with(commands: &'static [CommandSpec], args: &[OsString]) -> Parsed {
    let mut root = strict_command_from(commands);
    let argv: Vec<OsString> = std::iter::once(OsString::from("bead"))
        .chain(args.iter().cloned())
        .collect();
    let matches = match root.try_get_matches_from_mut(&argv) {
        Ok(matches) => matches,
        Err(strict_err) => {
            if let Some(asked) = help_asked_beneath(&strict_err, args) {
                return parse_with(commands, &asked);
            }
            let kind = strict_err.kind();
            let (page, globals) = scan_fallback_in(commands, args, kind);
            if kind == ErrorKind::DisplayHelp {
                return Parsed::Help(page, globals);
            }
            let mut error = usage_error(strict_err, command_from(commands, None), &argv);
            synonyms::suggest(&mut error, commands, &page);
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
    let mut path: Vec<&'static CommandSpec> = Vec::new();
    let mut active_matches = &matches;
    let mut table = commands;
    while let Some((name, sub)) = active_matches.subcommand() {
        let Some(spec) = find_in(table, name) else {
            break;
        };
        path.push(spec);
        active_matches = sub;
        table = spec.subcommands;
    }
    let Some(&spec) = path.last() else {
        return Parsed::Help(Page::Top, globals);
    };
    if spec.bare_action == BareAction::ShowHelp {
        return Parsed::Help(Page::Command(path), globals);
    }
    let mut values = Vec::with_capacity(spec.args.len());
    for arg in spec.args {
        match value(arg, active_matches) {
            Ok(value) => values.push((arg.dest, value)),
            Err(message) => {
                let error = match find_subcommand_mut_path(&mut root, &path) {
                    Some(sub) => sub.error(ErrorKind::ArgumentConflict, message),
                    None => root.error(ErrorKind::ArgumentConflict, message),
                };
                return Parsed::Usage(usage(&error, args), globals);
            }
        }
    }
    Parsed::Command(Namespace { path, spec, values }, globals)
}

fn value(arg: &ArgSpec, matches: &ArgMatches) -> Result<Value, String> {
    if arg.value == ArgValue::Flag {
        return Ok(Value::Bool(matches.get_flag(arg.dest)));
    }
    if matches.value_source(arg.dest) != Some(ValueSource::CommandLine) {
        return Ok(match arg.nargs {
            Nargs::ZeroOrMore => Value::List(Vec::new()),
            _ => default(arg),
        });
    }
    if arg.is_int() {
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

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_nested;
