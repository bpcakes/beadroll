mod build;
mod globals;
mod prefixes;
mod receipt;
mod synonyms;

use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::Int;
use beadroll_core::text::parse_integer;
#[cfg(test)]
pub(crate) use build::command;
pub(super) use build::command_from;
use build::strict_command_from;
use clap::ArgMatches;
use clap::error::ErrorKind;
use clap::parser::ValueSource;
pub(super) use globals::GLOBAL;
pub(crate) use globals::Globals;
use globals::{globals_from, scan_fallback_in};
pub(super) use prefixes::find_subcommand_mut_path;
use prefixes::{help_asked_beneath, usage, usage_error};

use super::spec::{Action, ArgSpec, ArgValue, BareAction, COMMANDS, CommandSpec, Nargs, find_in};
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
