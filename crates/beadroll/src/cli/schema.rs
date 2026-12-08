use std::ffi::OsStr;

use beadroll_core::code::{Code, RetryPolicy};
use beadroll_core::event::FORMAT;
use beadroll_core::json::{Fields, Value};

use super::layout::lay_out;
use super::parse::{GLOBAL, default_json};
use super::spec::{Action, ArgRole, ArgSpec, ArgValue, COMMANDS, CommandSpec, Nargs, Scope, find};
use crate::commands::{Failure, Line, Outcome, ProjectTarget, Tone, VERSION};

pub(crate) fn run(command_name: Option<&OsStr>) -> Result<Outcome, Failure> {
    let commands: Vec<&CommandSpec> = match command_name.filter(|n| !n.is_empty()) {
        Some(name) => {
            let Some(spec) = name.to_str().and_then(find) else {
                return Err(Failure::new(
                    Code::Usage,
                    format!(
                        "unknown command {}; try `bead schema --json`",
                        beadroll_core::text::repr_str(&name.to_string_lossy())
                    ),
                ));
            };
            vec![spec]
        }
        None => COMMANDS.iter().collect(),
    };
    let globals: Vec<Value> = GLOBAL
        .iter()
        .map(|global| {
            Fields::new()
                .with("flag", format!("--{}", global.name))
                .with_some("metavar", global.metavar)
                .with("takes_value", global.metavar.is_some())
                .with_some("enum", global.choices.map(<[_]>::to_vec))
                .with("help", global.help)
                .into_value()
        })
        .collect();
    let command_values: Vec<Value> = commands.iter().map(|spec| command_schema(spec)).collect();
    let error_values: Vec<Value> = Code::ALL.into_iter().map(error_schema).collect();
    let lines = render_human(&commands);
    let result = Fields::new()
        .with("version", VERSION)
        .with("format", FORMAT)
        .with("global_options", globals)
        .with("commands", command_values)
        .with("error_codes", error_values)
        .into_value();
    Ok(Outcome::new(result, lines))
}

fn render_human(commands: &[&CommandSpec]) -> Vec<Line> {
    let mut lines = vec![Line::toned(
        Tone::Strong,
        format!(
            "bead {VERSION} schema (format {FORMAT}): {} command(s), {} error codes — use --json \
             for machine-readable output.",
            commands.len(),
            Code::ALL.len()
        ),
    )];
    for spec in commands {
        lines.push(
            Line::toned(Tone::Id, format!("  {:<12}", spec.name)).with(Tone::Plain, spec.help),
        );
    }
    lines
}

fn command_schema(spec: &CommandSpec) -> Value {
    let scope = match spec.scope {
        Scope::Workspace => "workspace",
        Scope::Free => "free",
        Scope::Home => "home",
    };
    let args: Vec<Value> = spec.args.iter().map(arg_schema).collect();
    let epilog = spec
        .epilog
        .map(|blocks| lay_out(blocks, None).trim_end().to_owned());
    Fields::new()
        .with("name", spec.name)
        .with("help", spec.help)
        .with("scope", scope)
        .with_some(
            "project_target",
            spec.project_target.map(project_target_schema),
        )
        .with_some("epilog", epilog)
        .with("args", args)
        .into_value()
}

fn project_target_schema(target: ProjectTarget) -> Value {
    match target {
        ProjectTarget::Root => Fields::new().with("kind", "root").into_value(),
        ProjectTarget::ArrayKey(key) => Fields::new()
            .with("kind", "array_key")
            .with("key", key)
            .into_value(),
    }
}

fn arg_schema(arg: &ArgSpec) -> Value {
    let nargs = match arg.nargs {
        Nargs::Zero => "zero",
        Nargs::One => "one",
        Nargs::Optional => "optional",
        Nargs::ZeroOrMore => "zero_or_more",
        Nargs::OneOrMore => "one_or_more",
    };
    let action = match arg.action {
        Action::Store => "store",
        Action::StoreTrue => "flag",
        Action::Append => "append",
        Action::Once => "once",
    };
    let (kind, format, minimum, choices) = match arg.value {
        ArgValue::Flag => ("boolean", None, None, None),
        ArgValue::Text => ("string", None, None, None),
        ArgValue::IssueRef => ("string", Some("issue_ref"), None, None),
        ArgValue::Int { min } => ("integer", None, min, None),
        ArgValue::Choice(values) => ("string", None, None, Some(values.to_vec())),
    };
    let role = match arg.role {
        ArgRole::Semantic(_) => "semantic",
        ArgRole::Presentation => "presentation",
    };
    let flags: Vec<&str> = arg.flags.to_vec();
    let aliases: Vec<&str> = arg.aliases.to_vec();
    Fields::new()
        .with("name", arg.dest)
        .with("positional", arg.is_positional())
        .with_non_empty("flags", flags)
        .with_non_empty("aliases", aliases)
        .with_some("metavar", arg.metavar)
        .with("nargs", nargs)
        .with("action", action)
        .with("type", kind)
        .with_some("format", format)
        .with_some("minimum", minimum)
        .with_some("enum", choices)
        .with_some("default", default_json(arg))
        .with("role", role)
        .with_some("help", arg.help)
        .with("exclusive", arg.exclusive_group.is_some())
        .with_some("exclusive_group", arg.exclusive_group)
        .with_some("requires", arg.requires)
        .with_some("scope_with", arg.scope_with)
        .with_some(
            "scoped_cardinality",
            arg.scope_with.map(|flag| {
                Fields::new()
                    .with("flag", format!("--{flag}"))
                    .with("min", 0_i64)
                    .with("max", 1_i64)
                    .into_value()
            }),
        )
        .into_value()
}

pub(super) fn error_schema(code: Code) -> Value {
    let spec = code.spec();
    Fields::new()
        .with("code", spec.code.as_str())
        .with("retryable", spec.retryability == RetryPolicy::Always)
        .with("retryability", spec.retryability.as_str())
        .with("human_required", spec.human_required)
        .with("group", spec.group.label())
        .with("description", spec.description)
        .with("recovery", spec.default_hint)
        .into_value()
}
