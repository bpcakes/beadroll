use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use clap::builder::TypedValueParser;
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, Command};

use super::Page;
use crate::cli::paint::When;
use crate::cli::spec::{CommandSpec, Nargs, find};
use crate::commands::OutputMode;

pub(super) const GLOBAL: [(&str, Option<&str>, &str); 3] = [
    (
        "json",
        None,
        "machine output: one JSON document; an error as {\"error\": {\"code\", \"message\"}} on \
         stderr",
    ),
    (
        "actor",
        Some("NAME"),
        "the name to record and hold claims as",
    ),
    (
        "color",
        Some("WHEN"),
        "auto (the default: on a terminal, unless NO_COLOR), always or never",
    ),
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

pub(super) fn global_arg(
    (name, value, help): (&'static str, Option<&'static str>, &'static str),
) -> Arg {
    let arg = Arg::new(name)
        .long(name)
        .help(help)
        .global(true)
        .help_heading("Global options");
    match name {
        "json" => arg.action(ArgAction::SetTrue),
        "actor" => arg
            .value_name(value.unwrap_or("NAME"))
            .action(ArgAction::Set)
            .value_parser(clap::value_parser!(OsString)),
        "color" => arg
            .value_name(value.unwrap_or("WHEN"))
            .action(ArgAction::Set)
            .value_parser(ColorWhen),
        _ => arg.action(ArgAction::SetTrue),
    }
}

pub(super) fn globals_from(matches: &ArgMatches) -> Globals {
    let active = matches.subcommand().map_or(matches, |(_, sub)| sub);
    let output = if active.get_flag("json") || matches.get_flag("json") {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let actor = active
        .get_one::<OsString>("actor")
        .or_else(|| matches.get_one::<OsString>("actor"))
        .cloned();
    let color = active
        .get_one::<When>("color")
        .or_else(|| matches.get_one::<When>("color"))
        .copied()
        .unwrap_or(When::Auto);
    Globals {
        output,
        actor,
        color,
    }
}

pub(super) fn scan_fallback(args: &[OsString]) -> (Page, Globals) {
    let mut page = Page::Top;
    let mut spec: Option<&'static CommandSpec> = None;
    let mut help_seen = false;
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
        match spec {
            None => {
                if is_help_flag(token) {
                    help_seen = true;
                } else if token != "-V"
                    && token != "--version"
                    && !token.as_bytes().starts_with(b"-")
                {
                    spec = token.to_str().and_then(find);
                    if !help_seen && let Some(found) = spec {
                        page = Page::Command(found);
                    }
                }
                index += 1;
            }
            Some(active) if takes_value(active, token) => {
                index += usize::from(index + 1 < args.len()) + 1;
            }
            Some(_) => {
                index += 1;
            }
        }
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

fn takes_value(spec: &CommandSpec, token: &OsStr) -> bool {
    let Some(text) = token.to_str() else {
        return false;
    };
    if text.contains('=') || !text.starts_with('-') || text == "-" {
        return false;
    }
    spec.args.iter().any(|arg| {
        arg.nargs != Nargs::Zero
            && (arg.flags.contains(&text)
                || arg
                    .aliases
                    .iter()
                    .any(|alias| text.strip_prefix("--") == Some(*alias)))
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::Globals;
    use crate::cli::paint::When;
    use crate::cli::parse::{Namespace, Page, Parsed, parse};
    use crate::commands::OutputMode;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn parsed(list: &[&str]) -> (Namespace, Globals) {
        match parse(&args(list)) {
            Parsed::Command(namespace, globals) => (namespace, globals),
            other => panic!("{list:?}: {other:?}"),
        }
    }

    fn text(namespace: &Namespace, dest: &str) -> Option<String> {
        namespace
            .text(dest)
            .map(|value| value.to_string_lossy().into_owned())
    }

    #[test]
    fn global_flags_do_not_steal_option_values() {
        let (ns, globals) = parsed(&[
            "--actor",
            "alice",
            "create",
            "Task",
            "-d",
            "--actor=bob",
            "--offline",
        ]);
        assert_eq!(globals.actor, Some(OsString::from("alice")));
        assert_eq!(globals.output, OutputMode::Human);
        assert_eq!(text(&ns, "description"), Some("--actor=bob".into()));
        assert!(ns.flag("offline"));

        let (ns, globals) = parsed(&["create", "Task", "-d", "--color=always", "--offline"]);
        assert_eq!(globals.color, When::Auto);
        assert_eq!(text(&ns, "description"), Some("--color=always".into()));
        assert!(ns.flag("offline"));

        let (ns, globals) = parsed(&["create", "Task", "-d", "--json", "--offline"]);
        assert_eq!(globals.output, OutputMode::Human);
        assert_eq!(text(&ns, "description"), Some("--json".into()));
        assert!(ns.flag("offline"));

        let (ns, globals) = parsed(&["create", "Task", "-d", "--help", "--offline"]);
        assert_eq!(globals.output, OutputMode::Human);
        assert_eq!(text(&ns, "description"), Some("--help".into()));
        assert!(ns.flag("offline"));

        let (ns, globals) = parsed(&["create", "Task", "-d", "--version", "--offline"]);
        assert_eq!(globals.output, OutputMode::Human);
        assert_eq!(text(&ns, "description"), Some("--version".into()));
        assert!(ns.flag("offline"));
    }

    #[test]
    fn repeated_global_flags_follow_last_wins_and_stop_at_double_dash() {
        let (ns, globals) = parsed(&[
            "--actor",
            "first",
            "--color=always",
            "list",
            "--actor=second",
            "--color",
            "never",
            "--json",
        ]);
        assert_eq!(ns.spec.name, "list");
        assert_eq!(globals.output, OutputMode::Json);
        assert_eq!(globals.actor, Some(OsString::from("second")));
        assert_eq!(globals.color, When::Never);

        let (ns, globals) = parsed(&[
            "--actor", "first", "--actor", "second", "list", "--color", "never", "--color",
            "always",
        ]);
        assert_eq!(ns.spec.name, "list");
        assert_eq!(globals.actor, Some(OsString::from("second")));
        assert_eq!(globals.color, When::Always);

        let (ns, globals) = parsed(&["create", "--", "--actor=literal"]);
        assert_eq!(globals.actor, None);
        assert_eq!(text(&ns, "title_pos"), Some("--actor=literal".into()));
    }

    #[test]
    fn top_level_version_and_help_preserve_globals() {
        assert!(matches!(
            parse(&args(&["--version"])),
            Parsed::Version(Globals {
                output: OutputMode::Human,
                ..
            })
        ));
        assert!(matches!(
            parse(&args(&["--json", "-V"])),
            Parsed::Version(Globals {
                output: OutputMode::Json,
                ..
            })
        ));
        assert!(matches!(
            parse(&args(&["--version", "--json"])),
            Parsed::Version(Globals {
                output: OutputMode::Json,
                ..
            })
        ));
        assert!(matches!(
            parse(&args(&["--version", "list"])),
            Parsed::Usage(_, _)
        ));
        assert!(matches!(
            parse(&args(&["--json"])),
            Parsed::Help(
                Page::Top,
                Globals {
                    output: OutputMode::Json,
                    ..
                }
            )
        ));
        assert!(matches!(
            parse(&args(&["create", "--help", "--json"])),
            Parsed::Help(
                Page::Command(spec),
                Globals {
                    output: OutputMode::Json,
                    ..
                }
            ) if spec.name == "create"
        ));
    }

    #[test]
    fn usage_errors_preserve_json_and_color_without_reading_option_values() {
        assert!(matches!(
            parse(&args(&["info", "--actor", "--json"])),
            Parsed::Usage(
                _,
                Globals {
                    output: OutputMode::Json,
                    ..
                }
            )
        ));
        assert!(matches!(
            parse(&args(&["update", "-d", "--json"])),
            Parsed::Usage(
                _,
                Globals {
                    output: OutputMode::Human,
                    ..
                }
            )
        ));
        assert!(matches!(
            parse(&args(&["--color=always", "--unknown"])),
            Parsed::Usage(
                _,
                Globals {
                    color: When::Always,
                    ..
                }
            )
        ));
        assert!(matches!(
            parse(&args(&["--color=sometimes", "list", "--json"])),
            Parsed::Usage(
                _,
                Globals {
                    output: OutputMode::Json,
                    color: When::Auto,
                    ..
                }
            )
        ));
    }
}
