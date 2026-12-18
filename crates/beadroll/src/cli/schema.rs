use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::FORMAT;
use beadroll_core::json::{Fields, Value};

use super::layout::lay_out;
use super::parse::{GLOBAL, default_json};
use super::spec::{
    Action, ArgRole, ArgSpec, ArgValue, COMMANDS, CommandId, CommandSpec, Nargs, find,
};
use crate::commands::{
    Failure, Line, ProjectTarget, ProjectionSpec, ProjectionVariant, Reply, Tone, VERSION,
};

pub(crate) fn run(command_name: Option<&OsStr>) -> Result<Reply, Failure> {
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
                .with_some("default", global.default)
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
    Ok(Reply::new(result, lines))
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
            Line::toned(Tone::Id, format!("  {:<12}", spec.id.as_str()))
                .with(Tone::Plain, spec.help),
        );
    }
    lines
}

fn command_schema(spec: &CommandSpec) -> Value {
    let scope = match spec.id {
        CommandId::Workspace(_) => "workspace",
        CommandId::Free(_) | CommandId::Schema => "free",
        CommandId::Recap => "home",
    };
    let args: Vec<Value> = spec.args.iter().map(arg_schema).collect();
    let epilog = spec
        .epilog
        .map(|blocks| lay_out(blocks, None).trim_end().to_owned());
    Fields::new()
        .with("name", spec.id.as_str())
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

fn project_target_schema(spec: ProjectionSpec) -> Value {
    let variants: Vec<Value> = spec
        .variants
        .iter()
        .copied()
        .map(projection_variant_schema)
        .collect();
    projection_fields(spec.target, spec.fields)
        .with_non_empty("variants", variants)
        .into_value()
}

fn projection_variant_schema(variant: ProjectionVariant) -> Value {
    let mut fields = Fields::new().with("when", variant.when);
    match variant.target {
        ProjectTarget::Root => {
            fields = fields.with("kind", "root");
        }
        ProjectTarget::ArrayKey(key) => {
            fields = fields.with("kind", "array_key").with("key", key);
        }
    }
    fields
        .with("fields", flatten_fields(variant.fields))
        .into_value()
}

fn projection_fields(target: ProjectTarget, groups: &[&[&str]]) -> Fields {
    let fields = flatten_fields(groups);
    match target {
        ProjectTarget::Root => Fields::new().with("kind", "root").with("fields", fields),
        ProjectTarget::ArrayKey(key) => Fields::new()
            .with("kind", "array_key")
            .with("key", key)
            .with("fields", fields),
    }
}

fn flatten_fields<'a>(groups: &[&[&'a str]]) -> Vec<&'a str> {
    groups
        .iter()
        .flat_map(|group| group.iter().copied())
        .collect()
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
    let (kind, format, minimum, maximum, choices) = match arg.value {
        ArgValue::Flag => ("boolean", None, None, None, None),
        ArgValue::Text => ("string", None, None, None, None),
        ArgValue::IssueRef => ("string", Some("issue_ref"), None, None, None),
        ArgValue::FieldList => ("string", Some("field_list"), None, None, None),
        ArgValue::Int { min, max } => ("integer", None, min, max, None),
        ArgValue::Choice(values) => ("string", None, None, None, Some(values.to_vec())),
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
        .with("required", arg.is_required())
        .with_non_empty("flags", flags)
        .with_non_empty("aliases", aliases)
        .with_some("metavar", arg.metavar)
        .with("nargs", nargs)
        .with("action", action)
        .with("type", kind)
        .with_some("format", format)
        .with_some("minimum", minimum)
        .with_some("maximum", maximum)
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
        .with("retryability", spec.retryability.as_str())
        .with("human_required", spec.human_required)
        .with("group", spec.group.label())
        .with("description", spec.description)
        .with("recovery", spec.default_hint)
        .into_value()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use beadroll_core::json::Value;
    use beadroll_test_support::json_find;

    use super::run;

    fn schema_doc(command: Option<&str>) -> Value {
        run(command.map(OsStr::new))
            .expect("schema builds")
            .result()
    }

    /// Returns the arguments of the only command in a filtered schema.
    fn arguments(doc: &Value) -> &Value {
        let [command] = doc
            .get("commands")
            .and_then(Value::as_array)
            .expect("commands")
        else {
            panic!("expected exactly one command in a filtered schema");
        };
        command.get("args").expect("args")
    }

    #[test]
    fn schema_list_exports_boolean_and_int_types_and_defaults() {
        let doc = schema_doc(Some("list"));
        let args = arguments(&doc);
        let all_flag = json_find(args, "name", "all");
        assert_eq!(
            all_flag.get("type").and_then(Value::as_str),
            Some("boolean")
        );
        assert_eq!(all_flag.get("default"), Some(&Value::Bool(false)));

        let limit_arg = json_find(args, "name", "limit");
        assert_eq!(
            limit_arg.get("type").and_then(Value::as_str),
            Some("integer")
        );
        assert_eq!(limit_arg.get("default").and_then(Value::as_i64), Some(50));
    }

    #[test]
    fn count_schema_shares_list_filters_and_replaces_display_options_with_grouping() {
        let list = schema_doc(Some("list"));
        let count = schema_doc(Some("count"));
        let filters = arguments(&list)
            .as_array()
            .unwrap()
            .iter()
            .filter(|arg| {
                !matches!(
                    arg["name"].as_str(),
                    Some("limit" | "offset" | "sort" | "fields")
                )
            })
            .collect::<Vec<_>>();
        let args = arguments(&count);
        let by = json_find(args, "name", "by");
        assert_eq!(
            by["enum"],
            Value::from(vec!["status", "label", "type", "priority", "assignee"])
        );
        assert_eq!(
            args.as_array()
                .unwrap()
                .iter()
                .filter(|arg| *arg != by)
                .collect::<Vec<_>>(),
            filters
        );
        let help = count["commands"][0]["epilog"].as_str().unwrap();
        for term in ["(unlabeled)", "(unassigned)", "null key"] {
            assert!(help.contains(term), "{help}");
        }
    }

    #[test]
    fn schema_error_guidance_matches_io_and_unresolved_contracts() {
        let doc = schema_doc(None);
        let errors = doc.get("error_codes").expect("error_codes");
        let io_entry = json_find(errors, "code", "IO");
        let io_desc = io_entry
            .get("description")
            .and_then(Value::as_str)
            .expect("IO description");
        assert!(
            !io_desc.contains("nothing was left half-done"),
            "{io_entry:?}"
        );

        let unresolved = json_find(errors, "code", "UNRESOLVED");
        assert!(unresolved.get("retryable").is_none(), "{unresolved:?}");
        assert_eq!(
            unresolved.get("retryability").and_then(Value::as_str),
            Some("conditional")
        );
        let recovery = unresolved
            .get("recovery")
            .and_then(Value::as_str)
            .expect("UNRESOLVED recovery");
        assert!(
            recovery.contains("retryable")
                && recovery.contains("hint")
                && recovery.contains("bead claims"),
            "{unresolved:?}"
        );
    }

    #[test]
    fn schema_resolve_marks_take_and_value_exclusive() {
        let doc = schema_doc(Some("resolve"));
        let args = arguments(&doc).as_array().expect("args");
        for flag in ["--take", "--value"] {
            let entry = args
                .iter()
                .find(|opt| {
                    opt.get("flags")
                        .and_then(Value::as_array)
                        .is_some_and(|flags| flags.iter().any(|f| f.as_str() == Some(flag)))
                })
                .unwrap_or_else(|| panic!("missing {flag} in resolve schema"));
            assert_eq!(entry.get("exclusive"), Some(&Value::Bool(true)));
            assert!(
                entry
                    .get("exclusive_group")
                    .and_then(Value::as_str)
                    .is_some(),
                "{flag} missing exclusive_group: {entry:?}"
            );
        }
    }

    #[test]
    fn schema_marks_required_options_and_positionals() {
        for (name, expected) in [
            (
                "takeover",
                &[("reason", true), ("ids", true), ("offline", false)][..],
            ),
            ("close", &[("reason", false), ("ids", true)]),
            (
                "duplicate",
                &[("id", true), ("of", true), ("reason", false)],
            ),
            (
                "supersede",
                &[("id", true), ("with", true), ("reason", false)],
            ),
            ("tree", &[("root", false)]),
        ] {
            let doc = schema_doc(Some(name));
            let args = arguments(&doc);
            for &(field, required) in expected {
                assert_eq!(
                    json_find(args, "name", field).get("required"),
                    Some(&Value::Bool(required)),
                    "{name} {field}"
                );
            }
        }
    }
}
