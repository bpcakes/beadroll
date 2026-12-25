use std::ffi::{OsStr, OsString};

use beadroll_core::json::Int;
use beadroll_core::text::parse_integer;
use clap::builder::TypedValueParser;
use clap::builder::styling::{AnsiColor, Styles};
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgGroup, Command};

use super::globals::{GLOBAL, global_arg};
use super::prefixes::{LongOwner, command_longs, help_arg, root_longs, unambiguous_prefixes};
use crate::cli::layout::lay_out_lines;
use crate::cli::paint::{Color, render_all};
use crate::cli::spec::{
    Action, ArgSpec, ArgValue, CommandId, CommandSpec, DESCRIPTION, Nargs, Required,
};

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
    command_from(&crate::cli::spec::COMMANDS, width)
}

pub(in crate::cli) fn command_from(
    commands: &'static [CommandSpec],
    width: Option<usize>,
) -> Command {
    build_command_from(commands, width, Matching::Native)
}

pub(super) fn strict_command_from(commands: &'static [CommandSpec]) -> Command {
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
