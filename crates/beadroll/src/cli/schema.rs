use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::FORMAT;
use beadroll_core::json::{Fields, Value};
use beadroll_core::text::parse_integer;

use super::parse::GLOBAL;
use super::spec::{Action, ArgSpec, COMMANDS, CommandSpec, Kind, Nargs, Scope, find};
use crate::commands::{Failure, Line, Outcome, Tone, VERSION};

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
        .map(|(name, value, help)| {
            Fields::new()
                .with("flag", format!("--{name}"))
                .with_some("metavar", *value)
                .with("takes_value", value.is_some())
                .with("help", *help)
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
    Fields::new()
        .with("name", spec.name)
        .with("help", spec.help)
        .with("scope", scope)
        .with("args", args)
        .into_value()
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
    let kind = match (arg.action, arg.kind) {
        (Action::StoreTrue, _) => "boolean",
        (_, Kind::Text) => "string",
        (_, Kind::Int) => "integer",
    };
    let default = match (arg.action, arg.kind, arg.default) {
        (Action::StoreTrue, _, _) => Some(Value::Bool(false)),
        (_, Kind::Int, Some(number)) => parse_integer(number).map(Value::Int),
        (_, _, Some(text)) => Some(Value::from(text)),
        _ => None,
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
        .with_some("default", default)
        .with_some("help", arg.help)
        .with("exclusive", arg.exclusive)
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

struct CodeGuidance {
    code: Code,
    retryable: bool,
    human_required: bool,
    description: &'static str,
    recovery: &'static str,
}

const CODE_GUIDANCE: [CodeGuidance; 27] = [
    CodeGuidance {
        code: Code::AlreadyClaimed,
        retryable: false,
        human_required: false,
        description: "the issue is already claimed by another owner",
        recovery: "pick another issue with `bead claim --next`, or `bead takeover ID -r \"...\"` if continuing your own earlier session",
    },
    CodeGuidance {
        code: Code::AttemptFork,
        retryable: false,
        human_required: true,
        description: "a published claim attempt diverged from the local copy",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::ClaimedByOther,
        retryable: false,
        human_required: false,
        description: "the issue is claimed by another owner",
        recovery: "inspect `bead claims`, then use `bead takeover` or `--force` only after verifying",
    },
    CodeGuidance {
        code: Code::Config,
        retryable: false,
        human_required: true,
        description: "a setting or `.beadroll.json` is unusable",
        recovery: "fix the named setting or `.beadroll.json`",
    },
    CodeGuidance {
        code: Code::Cycle,
        retryable: false,
        human_required: false,
        description: "the requested dependency would create a cycle",
        recovery: "inspect the cycle path in error details or `bead dep cycles` and adjust dependencies",
    },
    CodeGuidance {
        code: Code::FormatUnsupported,
        retryable: false,
        human_required: true,
        description: "the published tracker uses a newer format than this bead binary",
        recovery: "upgrade bead",
    },
    CodeGuidance {
        code: Code::GitError,
        retryable: false,
        human_required: false,
        description: "a git subprocess failed",
        recovery: "inspect the quoted git error message",
    },
    CodeGuidance {
        code: Code::Identity,
        retryable: false,
        human_required: true,
        description: "this machine's replica identity is damaged or duplicated elsewhere",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::Io,
        retryable: false,
        human_required: false,
        description: "the store or a file could not be read or written",
        recovery: "check path permissions or sandbox write rules for the named path, and inspect state before retrying",
    },
    CodeGuidance {
        code: Code::IssueNotFound,
        retryable: false,
        human_required: false,
        description: "no issue matches the requested key or UID",
        recovery: "check `details.renamed_to` or `details.suggestions`, or list issues with `bead list`",
    },
    CodeGuidance {
        code: Code::JournalFork,
        retryable: false,
        human_required: true,
        description: "this machine's published journal diverged from the local journal",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::KeySpace,
        retryable: false,
        human_required: true,
        description: "no free issue key remains",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::ManifestMissing,
        retryable: false,
        human_required: true,
        description: "the published tracker has no readable manifest",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::NoRemote,
        retryable: false,
        human_required: false,
        description: "this tracker has no coordination remote",
        recovery: "pass `--remote NAME_OR_URL` or keep using it locally",
    },
    CodeGuidance {
        code: Code::NoWorkspace,
        retryable: false,
        human_required: false,
        description: "not inside a git checkout and BEAD_WORKSPACE is not set",
        recovery: "run bead from a git checkout or set BEAD_WORKSPACE",
    },
    CodeGuidance {
        code: Code::NotInitialized,
        retryable: false,
        human_required: false,
        description: "no tracker exists here yet",
        recovery: "run `bead sync` to join a published tracker, or `bead init` to start one",
    },
    CodeGuidance {
        code: Code::NotOwner,
        retryable: false,
        human_required: false,
        description: "you do not hold the active claim on this issue",
        recovery: "inspect `bead claims` or `bead show ID`",
    },
    CodeGuidance {
        code: Code::RemoteDamaged,
        retryable: false,
        human_required: true,
        description: "the remote lost objects needed by the published tracker",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::RemoteRefused,
        retryable: false,
        human_required: true,
        description: "the remote refused updates to bead's coordination ref",
        recovery: "report to a human; retrying will not help",
    },
    CodeGuidance {
        code: Code::RemoteUnreachable,
        retryable: true,
        human_required: false,
        description: "the coordination remote could not be reached",
        recovery: "nothing is lost; retry later or run `bead sync` once online",
    },
    CodeGuidance {
        code: Code::StatusConflict,
        retryable: false,
        human_required: false,
        description: "two machines set different statuses concurrently",
        recovery: "inspect with `bead conflicts` or `bead show ID` and settle with `bead resolve ID`",
    },
    CodeGuidance {
        code: Code::SyncConflict,
        retryable: true,
        human_required: false,
        description: "the remote ref moved concurrently across all retry rounds",
        recovery: "retry the command",
    },
    CodeGuidance {
        code: Code::SyncRepoDamaged,
        retryable: false,
        human_required: false,
        description: "this machine's disposable sync.git cache is damaged after a rebuild",
        recovery: "delete the sync.git directory (nothing in it is the sole copy) and retry",
    },
    CodeGuidance {
        code: Code::Unresolved,
        retryable: false,
        human_required: false,
        description: "an ownership attempt awaits remote confirmation, its accepted attempt file \
                      is damaged/incompatible, or its targets cannot be matched after sync",
        recovery: "inspect the error's retryable and hint fields: run `bead sync` when retryable \
                   is true; when retryable is false, follow hint (`bead claims` to see what you \
                   hold, or inspect the damaged accepted attempt file)",
    },
    CodeGuidance {
        code: Code::Usage,
        retryable: false,
        human_required: false,
        description: "invalid command-line usage",
        recovery: "see `bead help COMMAND` or `bead schema --json`",
    },
    CodeGuidance {
        code: Code::Validation,
        retryable: false,
        human_required: false,
        description: "an argument or state precondition failed validation",
        recovery: "fix the input per the error message",
    },
    CodeGuidance {
        code: Code::WorkspaceMismatch,
        retryable: false,
        human_required: false,
        description: "the published tracker belongs to a different workspace ID",
        recovery: "set BEAD_WORKSPACE as named in the error message",
    },
];

fn error_schema(code: Code) -> Value {
    let entry = CODE_GUIDANCE
        .iter()
        .find(|item| item.code == code)
        .unwrap_or(&CODE_GUIDANCE[0]);
    Fields::new()
        .with("code", code.as_str())
        .with("retryable", entry.retryable)
        .with("human_required", entry.human_required)
        .with("description", entry.description)
        .with("recovery", entry.recovery)
        .into_value()
}
