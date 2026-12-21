use clap::error::{ContextKind, ContextValue};

use super::prefixes::find_subcommand_mut_path;
use super::{Page, command_from};
use crate::cli::spec::CommandSpec;

/// Words people try, and the command that does what they mean.
const COMMANDS: [(&str, &str); 19] = [
    ("add", "create"),
    ("assign", "update"),
    ("comment", "comments add"),
    ("complete", "close"),
    ("done", "close"),
    ("edit", "update"),
    ("find", "search"),
    ("finish", "close"),
    ("grep", "search"),
    ("history", "log"),
    ("new", "create"),
    ("next", "ready"),
    ("note", "comments add"),
    ("remove", "delete"),
    ("rm", "delete"),
    ("start", "claim"),
    ("take", "claim"),
    ("unclaim", "release"),
    ("whoami", "info"),
];

/// Options people try, suggested only where the command at hand takes the one they mean.
const OPTIONS: [(&str, &str); 9] = [
    ("--body", "--description"),
    ("--comment", "--reason"),
    ("--desc", "--description"),
    ("--message", "--reason"),
    ("--msg", "--reason"),
    ("--tag", "--label"),
    ("--tags", "--label"),
    ("-m", "--reason"),
    ("-n", "--limit"),
];

pub(super) fn suggest(error: &mut clap::Error, commands: &'static [CommandSpec], page: &Page) {
    match page {
        Page::Top => suggest_command(error),
        Page::Command(path) => suggest_option(error, commands, path),
    }
}

fn suggest_command(error: &mut clap::Error) {
    if let Some(meant) = meant(error, ContextKind::InvalidSubcommand, &COMMANDS) {
        error.insert(
            ContextKind::SuggestedSubcommand,
            ContextValue::Strings(vec![meant.to_owned()]),
        );
    }
}

fn suggest_option(
    error: &mut clap::Error,
    commands: &'static [CommandSpec],
    path: &[&'static CommandSpec],
) {
    let Some(meant) = meant(error, ContextKind::InvalidArg, &OPTIONS) else {
        return;
    };
    let takes = |spec: &&CommandSpec| spec.args.iter().any(|arg| arg.flags.contains(&meant));
    if !path.last().is_some_and(takes) {
        return;
    }
    error.insert(
        ContextKind::SuggestedArg,
        ContextValue::String(meant.to_owned()),
    );
    error.remove(ContextKind::Suggested);
    // The usage clap wrote is built around the option it had guessed.
    let mut root = command_from(commands, None);
    root.build();
    if let Some(command) = find_subcommand_mut_path(&mut root, path) {
        let usage = command.render_usage();
        error.insert(ContextKind::Usage, ContextValue::StyledStr(usage));
    }
}

fn meant(
    error: &clap::Error,
    kind: ContextKind,
    known: &[(&str, &'static str)],
) -> Option<&'static str> {
    let ContextValue::String(tried) = error.get(kind)? else {
        return None;
    };
    known
        .iter()
        .find(|(word, _)| word == tried)
        .map(|(_, meant)| *meant)
}

#[cfg(test)]
mod tests {
    use super::{COMMANDS, OPTIONS};
    use crate::cli::spec;

    #[test]
    fn synonyms_name_real_commands_and_options_and_shadow_none() {
        for (tried, meant) in COMMANDS {
            assert!(spec::find_in(&spec::COMMANDS, tried).is_none(), "{tried}");
            let command = meant.split(' ').next().unwrap_or_default();
            assert!(spec::find_in(&spec::COMMANDS, command).is_some(), "{meant}");
        }
        for (tried, meant) in OPTIONS {
            let taken = spec::COMMANDS
                .iter()
                .any(|command| command.args.iter().any(|arg| arg.flags.contains(&meant)));
            assert!(taken, "{tried} suggests {meant}, which no command takes");
        }
    }
}
