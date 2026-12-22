use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, Command};

use super::Usage;
use super::globals::GLOBAL;
use crate::cli::spec::CommandSpec;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LongOwner {
    Arg(&'static str),
    Global(&'static str),
    Help,
    Version,
}

pub(super) fn root_longs() -> Vec<(LongOwner, &'static str)> {
    GLOBAL
        .iter()
        .map(|spec| (LongOwner::Global(spec.name), spec.name))
        .chain([(LongOwner::Version, "version"), (LongOwner::Help, "help")])
        .collect()
}

pub(super) fn command_longs(spec: &'static CommandSpec) -> Vec<(LongOwner, &'static str)> {
    let mut longs: Vec<(LongOwner, &'static str)> = GLOBAL
        .iter()
        .map(|global| (LongOwner::Global(global.name), global.name))
        .chain(std::iter::once((LongOwner::Help, "help")))
        .collect();
    for arg in spec.args {
        let owner = LongOwner::Arg(arg.dest);
        for flag in arg.flags {
            if let Some(long) = flag.strip_prefix("--") {
                longs.push((owner, long));
            }
        }
        for alias in arg.aliases {
            longs.push((owner, *alias));
        }
    }
    longs
}

pub(super) fn unambiguous_prefixes(
    owner: LongOwner,
    names: &[&'static str],
    all: &[(LongOwner, &'static str)],
) -> Vec<&'static str> {
    let mut prefixes = BTreeSet::new();
    for name in names {
        for (len, _) in name.char_indices().skip(1) {
            let prefix = &name[..len];
            if all.iter().any(|(_, existing)| *existing == prefix) {
                continue;
            }
            if all
                .iter()
                .all(|(other, existing)| !existing.starts_with(prefix) || *other == owner)
            {
                prefixes.insert(prefix);
            }
        }
    }
    prefixes.into_iter().collect()
}

pub(super) fn help_arg(all: &[(LongOwner, &'static str)]) -> Arg {
    let mut arg = Arg::new("help")
        .short('h')
        .long("help")
        .action(ArgAction::Help)
        .help("Print help");
    let prefixes = unambiguous_prefixes(LongOwner::Help, &["help"], all);
    if !prefixes.is_empty() {
        arg = arg.aliases(prefixes);
    }
    arg
}

pub(super) fn usage_error(
    strict_err: clap::Error,
    mut native: Command,
    argv: &[OsString],
) -> clap::Error {
    let native_err = native.try_get_matches_from_mut(argv).err();
    if let Some(prefix) = invalid_arg_flag(&strict_err)
        && let Some(full) = exact_only_long(prefix)
        && native_err.as_ref().and_then(invalid_arg_flag) != Some(prefix)
    {
        return native.error(
            ErrorKind::UnknownArgument,
            format!("write --{full} in full"),
        );
    }
    match native_err {
        Some(err) if err.kind() != ErrorKind::DisplayHelp => err,
        _ => strict_err,
    }
}

/// `bead board help post` asks for what `bead help board post` shows.
pub(super) fn help_asked_beneath(error: &clap::Error, args: &[OsString]) -> Option<Vec<OsString>> {
    let Some(ContextValue::String(unknown)) = error.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    let at = args.iter().position(|arg| arg == "help")?;
    if unknown != "help" || at == 0 {
        return None;
    }
    let mut asked = args.to_vec();
    asked[..=at].rotate_right(1);
    Some(asked)
}

fn invalid_arg_flag(error: &clap::Error) -> Option<&str> {
    if error.kind() != ErrorKind::UnknownArgument {
        return None;
    }
    match error.get(ContextKind::InvalidArg)? {
        ContextValue::String(raw) => {
            let name = raw.strip_prefix("--")?;
            Some(name.split_once('=').map_or(name, |(flag, _)| flag))
        }
        _ => None,
    }
}

fn exact_only_long(prefix: &str) -> Option<&'static str> {
    if prefix.is_empty() {
        return None;
    }
    ["json", "actor", "color", "version"]
        .into_iter()
        .find(|full| prefix.len() < full.len() && full.starts_with(prefix))
}

pub(in crate::cli) fn find_subcommand_mut_path<'a>(
    mut cmd: &'a mut Command,
    path: &[&CommandSpec],
) -> Option<&'a mut Command> {
    for spec in path {
        cmd = cmd.find_subcommand_mut(spec.id.as_str())?;
    }
    Some(cmd)
}

pub(super) fn usage(error: &clap::Error, args: &[OsString]) -> Usage {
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
    let mut message = said_once.into_bytes();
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
