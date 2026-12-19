use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::FORMAT;
use beadroll_core::json::{Fields, Value};

use super::layout::lay_out;
use super::parse::{GLOBAL, default_json};
use super::spec::{
    Action, ArgRole, ArgSpec, ArgValue, COMMANDS, CommandId, CommandSpec, Nargs, TokenLookup,
    join_path, resolve_command_tokens_in,
};
use crate::commands::{
    Failure, Line, ProjectTarget, ProjectionSpec, ProjectionVariant, Reply, Tone, VERSION,
};

pub(crate) fn run(command_tokens: &[OsString]) -> Result<Reply, Failure> {
    run_in(&COMMANDS, command_tokens)
}

fn run_in(commands: &'static [CommandSpec], command_tokens: &[OsString]) -> Result<Reply, Failure> {
    let selected: Vec<(String, &CommandSpec)> =
        match resolve_command_tokens_in(commands, command_tokens) {
            TokenLookup::Empty => commands
                .iter()
                .map(|spec| (spec.id.as_str().to_owned(), spec))
                .collect(),
            TokenLookup::Found(path) => {
                let Some(&leaf) = path.last() else {
                    return Err(Failure::new(
                        Code::Usage,
                        "unknown command ''; try `bead schema --json`",
                    ));
                };
                vec![(join_path(&path), leaf)]
            }
            TokenLookup::Unknown(raw) => {
                return Err(Failure::new(
                    Code::Usage,
                    format!(
                        "unknown command {}; try `bead schema --json`",
                        beadroll_core::text::repr_bytes(&raw)
                    ),
                ));
            }
        };
    let json_help = match selected.as_slice() {
        [(_, spec)] => spec.json_help,
        _ => None,
    };
    let globals: Vec<Value> = GLOBAL
        .iter()
        .map(|global| {
            let help = match (global.name, json_help) {
                ("json", Some(usage)) => usage,
                _ => global.help,
            };
            Fields::new()
                .with("flag", format!("--{}", global.name))
                .with_some("metavar", global.metavar)
                .with("takes_value", global.metavar.is_some())
                .with_some("enum", global.choices.map(<[_]>::to_vec))
                .with_some("default", global.default)
                .with("help", help)
                .into_value()
        })
        .collect();
    let command_values: Vec<Value> = selected
        .iter()
        .map(|(name, spec)| command_schema(name, spec))
        .collect();
    let error_values: Vec<Value> = Code::ALL.into_iter().map(error_schema).collect();
    let lines = render_human(&selected);
    let result = Fields::new()
        .with("version", VERSION)
        .with("format", FORMAT)
        .with("global_options", globals)
        .with("commands", command_values)
        .with("error_codes", error_values)
        .into_value();
    Ok(Reply::new(result, lines))
}

fn render_human(commands: &[(String, &CommandSpec)]) -> Vec<Line> {
    let mut lines = vec![Line::toned(
        Tone::Strong,
        format!(
            "bead {VERSION} schema (format {FORMAT}): {} command(s), {} error codes — use --json \
             for machine-readable output.",
            commands.len(),
            Code::ALL.len()
        ),
    )];
    let width = commands
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0)
        .max(10);
    for (name, spec) in commands {
        lines.push(
            Line::toned(Tone::Id, format!("  {name:<width$}  ")).with(Tone::Plain, spec.help),
        );
    }
    lines
}

fn command_schema(name: &str, spec: &CommandSpec) -> Value {
    let scope = match spec.id {
        CommandId::Workspace(_) => "workspace",
        CommandId::Free(_) | CommandId::Schema => "free",
        CommandId::Board | CommandId::BoardSub(_) => "board",
        CommandId::Recap => "home",
        #[cfg(test)]
        CommandId::Test(_) => "board",
    };
    let args: Vec<Value> = spec.args.iter().map(arg_schema).collect();
    let subcommands: Vec<Value> = spec
        .subcommands
        .iter()
        .map(|child| command_schema(child.id.as_str(), child))
        .collect();
    let epilog = spec
        .epilog
        .map(|blocks| lay_out(blocks, None).trim_end().to_owned());
    Fields::new()
        .with("name", name)
        .with_non_empty("aliases", spec.aliases.to_vec())
        .with("help", spec.help)
        .with("scope", scope)
        .with_some(
            "project_target",
            spec.project_target.map(project_target_schema),
        )
        .with_some("epilog", epilog)
        .with("args", args)
        .with_non_empty("required_groups", spec.required_groups.to_vec())
        .with_non_empty("subcommands", subcommands)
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
        .with_non_empty("conflicts_with", arg.conflicts_with.to_vec())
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
    use std::ffi::OsString;

    use beadroll_core::json::Value;
    use beadroll_test_support::json_find;

    use super::{run, run_in};
    use crate::cli::spec::{
        BareAction, CommandId, CommandSpec, Nargs, command, flag, opt, positional,
    };

    fn schema_doc(command: Option<&str>) -> Value {
        let tokens: Vec<OsString> = command.into_iter().map(OsString::from).collect();
        run(&tokens).expect("schema builds").result()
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

    #[test]
    fn schema_supports_nested_multi_token_lookup_and_preserves_format1_shape() {
        const SUB_ARGS: &[super::ArgSpec] = &[
            opt(&["--after"], "after").conflicts_with(&["inbox"]),
            flag(&["--inbox"], "inbox"),
            positional("handles", Nargs::OneOrMore).exclusive_group("ask_target"),
            flag(&["--clear"], "clear").exclusive_group("ask_target"),
        ];
        const SUBS: &[CommandSpec] =
            &[
                command(CommandId::Test("pending"), "show pending items", SUB_ARGS)
                    .aliases(&["queue"])
                    .required_groups(&["ask_target"]),
            ];
        const TABLE: &[CommandSpec] = &[command(CommandId::Test("board"), "board root", &[])
            .bare_action(BareAction::ShowHelp)
            .subcommands(SUBS)];

        // Root schema includes recursive subcommands and aliases on nested entries.
        let full = run_in(TABLE, &[]).unwrap().result();
        let board = &full.get("commands").unwrap().as_array().unwrap()[0];
        assert_eq!(board.get("scope").and_then(Value::as_str), Some("board"));
        let subs = board.get("subcommands").unwrap().as_array().unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].get("name").and_then(Value::as_str), Some("pending"));
        assert_eq!(
            subs[0]
                .get("aliases")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>()),
            Some(vec!["queue"])
        );

        // Multi-token, alias, and single space-separated token lookups all resolve cleanly.
        for tokens in [
            vec![OsString::from("board"), OsString::from("pending")],
            vec![OsString::from("board"), OsString::from("queue")],
            vec![OsString::from("board pending")],
        ] {
            let reply = run_in(TABLE, &tokens).unwrap();
            let rendered =
                crate::cli::paint::render_all(&reply.lines, crate::cli::paint::Color::Plain);
            assert!(
                rendered.contains("  board pending  show pending items"),
                "long nested name must keep separator before help text:\n{rendered}"
            );
            let doc = reply.result();
            let cmds = doc.get("commands").unwrap().as_array().unwrap();
            assert_eq!(cmds.len(), 1);
            assert_eq!(
                cmds[0].get("name").and_then(Value::as_str),
                Some("board pending")
            );
            let after = json_find(cmds[0].get("args").unwrap(), "name", "after");
            assert!(after.get("conflicts_with").is_some(), "{after:?}");
            let handles = json_find(cmds[0].get("args").unwrap(), "name", "handles");
            assert_eq!(
                handles.get("required"),
                Some(&Value::Bool(false)),
                "exclusive_group positional must not be marked unconditionally required: {handles:?}"
            );
        }

        // Whitespace-padded single tokens remain rejected as USAGE.
        for padded in [" board ", "board\n", "board  pending"] {
            assert!(
                run_in(TABLE, &[OsString::from(padded)]).is_err(),
                "padded query {padded:?} must be rejected"
            );
        }

        // Format 1 root commands keep identical schema keys (no empty subcommands/aliases/conflicts_with).
        let list_doc = schema_doc(Some("list"));
        let list_cmd = &list_doc.get("commands").unwrap().as_array().unwrap()[0];
        assert!(list_cmd.get("subcommands").is_none(), "{list_cmd:?}");
        assert!(list_cmd.get("aliases").is_none(), "{list_cmd:?}");
        assert!(list_cmd.get("required_groups").is_none(), "{list_cmd:?}");
        let all_arg = json_find(list_cmd.get("args").unwrap(), "name", "all");
        assert!(all_arg.get("conflicts_with").is_none(), "{all_arg:?}");
    }
}
