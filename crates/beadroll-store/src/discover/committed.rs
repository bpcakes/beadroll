use std::ffi::{OsStr, OsString};

use beadroll_core::configuration::Configuration;
use beadroll_git::{
    Ended, Env, Fact, Git, ObjectKind, Objects, Oid, Output, ReadError, WalkError, batch_answers,
    strip_text_bytes,
};

use super::Discovery;
use crate::error::Error;
use crate::landed::plumbing::{is_absent_stderr, is_corruption_stderr, is_missing_oid_stderr};
use crate::place::with_c_locale;
use crate::project::MAX_CONFIG_BYTES;
use crate::settings::Settings;

const COMMITTED_REFS: [&str; 2] = ["HEAD", "refs/remotes/origin/HEAD"];

const PROMISOR_KEYS: &str =
    r"^(extensions\.partialclone|remote\..+\.(promisor|partialclonefilter))$";

fn no_lazy_fetch(settings: &Settings) -> bool {
    settings.git.var("GIT_NO_LAZY_FETCH") == Some(OsStr::new("1"))
}

fn committed_input() -> Vec<u8> {
    COMMITTED_REFS
        .iter()
        .map(|r| format!("{r}:.beadroll.json\n"))
        .collect::<String>()
        .into_bytes()
}

pub(super) fn committed_query(settings: &Settings) -> Git<'_> {
    let args: &[&str] = if no_lazy_fetch(settings) {
        &["--no-lazy-fetch", "cat-file", "--batch"]
    } else {
        &["cat-file", "--batch"]
    };
    settings.git.git(args).input(committed_input())
}

pub(super) fn committed_config(
    settings: &Settings,
    answer: Result<Output, beadroll_git::Error>,
) -> Result<Configuration, Error> {
    let proc = answer?;
    if no_lazy_fetch(settings) {
        if proc.killed() || is_corruption_stderr(&proc.stderr) {
            return Err(Error::Git(proc.failed(&[OsStr::new("cat-file")])));
        }
        if !proc.success() {
            let common = settings.fact(Fact::CommonDir)?;
            if common.killed() {
                return Err(Error::Git(common.failed(&[OsStr::new("rev-parse")])));
            }
            if !common.success() {
                return Ok(Configuration::default());
            }
            if proc.ended == Ended::Exit(129) {
                return offline_committed_config(settings, Discovery::Workspace);
            }
            return Err(Error::Git(proc.failed(&[OsStr::new("cat-file")])));
        }
    }
    let out: &[u8] = if proc.success() { &proc.stdout } else { b"" };
    let answers = batch_answers(out, COMMITTED_REFS.len());
    for (name, answer) in COMMITTED_REFS.iter().zip(answers) {
        if let Some(object) = answer {
            if object.kind == ObjectKind::Blob {
                let origin = format!("{name}:.beadroll.json");
                return Configuration::read(&object.data)
                    .map_err(|error| Error::Config(error.message(&origin)));
            }
            continue;
        }
        if no_lazy_fetch(settings)
            && let Some(blob_oid) = committed_blob_in_tree(settings, name)?
        {
            let git = with_offline_c_locale(&settings.git)?;
            if !object_present_locally(&git, &blob_oid)? {
                return missing_committed_blob(settings, name);
            }
            return Err(Error::Git(proc.failed(&[OsStr::new("cat-file")])));
        }
    }
    Ok(Configuration::default())
}

fn with_offline_c_locale(git: &Env) -> Result<Env, Error> {
    let c_git = with_c_locale(git)?;
    let mut vars = c_git.vars().clone();
    vars.insert(OsString::from("GIT_ALLOW_PROTOCOL"), OsString::new());
    Ok(c_git.with_vars(vars)?)
}

fn committed_blob_in_tree(settings: &Settings, name: &str) -> Result<Option<Oid>, Error> {
    let git = with_offline_c_locale(&settings.git)?;
    let ls = git
        .git([
            "--no-lazy-fetch",
            "ls-tree",
            "--full-tree",
            name,
            "--",
            ".beadroll.json",
        ])
        .run()?;
    if ls.killed() || is_corruption_stderr(&ls.stderr) {
        return Err(Error::Git(ls.failed(&[OsStr::new("ls-tree")])));
    }
    if ls.success() {
        return Ok(parse_ls_tree_blob(&ls.stdout));
    }
    if is_absent_tree_stderr(&ls.stderr) {
        return Ok(None);
    }
    Err(Error::Git(ls.failed(&[OsStr::new("ls-tree")])))
}

fn missing_committed_blob(settings: &Settings, name: &str) -> Result<Configuration, Error> {
    let spec = format!("{name}:.beadroll.json");
    if has_promisor_remote(settings)? {
        if settings.var("BEAD_WORKSPACE").is_none() {
            return Err(missing_blob_error(&spec));
        }
        return Ok(Configuration::default());
    }
    Err(Error::Git(beadroll_git::Error::Failed {
        command: "cat-file".to_owned(),
        said: format!("{spec} is listed in the commit tree but its blob is missing or unreadable"),
    }))
}

fn has_promisor_remote(settings: &Settings) -> Result<bool, Error> {
    let out = settings
        .git
        .git(["config", "--null", "--get-regexp", PROMISOR_KEYS])
        .run()?;
    if out.ended == Ended::Exit(1) {
        return Ok(false);
    }
    if !out.success() {
        return Err(Error::Git(out.failed(&[OsStr::new("config")])));
    }
    Ok(parse_promisor_config_null(&out.stdout))
}

fn parse_promisor_config_null(stdout: &[u8]) -> bool {
    // Git registers promisor remotes additively and never removes them on a later `false`.
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let (key, value) = match entry.iter().position(|&b| b == b'\n') {
            Some(nl) => (&entry[..nl], Some(&entry[nl + 1..])),
            None => (entry, None),
        };
        let last_dot = key.iter().rposition(|&b| b == b'.');
        let var_name = last_dot.map_or(key, |pos| &key[pos + 1..]);
        if var_name.eq_ignore_ascii_case(b"promisor") {
            let truthy = match value {
                None => true,
                Some(raw) => is_git_truthy(raw),
            };
            if truthy {
                return true;
            }
        } else if var_name.eq_ignore_ascii_case(b"partialclonefilter")
            || (key.eq_ignore_ascii_case(b"extensions.partialclone")
                && value.is_some_and(|raw| !strip_text_bytes(raw).is_empty()))
        {
            return true;
        }
    }
    false
}

fn is_git_truthy(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(strip_text_bytes(raw)) else {
        return true;
    };
    if text.is_empty() {
        return false;
    }
    if let Ok(number) = text.parse::<i64>() {
        return number != 0;
    }
    !matches!(text.to_ascii_lowercase().as_str(), "false" | "no" | "off")
}

pub(super) fn offline_committed_config(
    settings: &Settings,
    mode: Discovery,
) -> Result<Configuration, Error> {
    if mode == Discovery::BoardLookup {
        let common = settings.fact(Fact::CommonDir)?;
        if common.killed() {
            return Err(Error::Git(common.failed(&[OsStr::new("rev-parse")])));
        }
        if !common.success() {
            return Ok(Configuration::default());
        }
    }
    let git = with_offline_c_locale(&settings.git)?;
    for name in COMMITTED_REFS {
        let tree_out = git
            .git([
                "rev-list",
                "--no-walk",
                "--missing=print",
                "--no-commit-header",
                "--format=%T",
                name,
                "--",
            ])
            .run()?;
        if tree_out.killed() || is_corruption_stderr(&tree_out.stderr) {
            return Err(Error::Git(tree_out.failed(&[OsStr::new("rev-list")])));
        }
        let unavailable = || {
            Error::Config(format!(
                "could not identify the tree for {name} during local issue lookup"
            ))
        };
        if !tree_out.success() {
            if !is_absent_ref_stderr(&tree_out.stderr) {
                return Err(Error::Git(tree_out.failed(&[OsStr::new("rev-list")])));
            }
            if mode == Discovery::Workspace || ref_is_absent(&git, name)? {
                continue;
            }
            return Err(unavailable());
        }
        let tree_line = strip_text_bytes(&tree_out.stdout);
        let Some(tree_oid) = std::str::from_utf8(tree_line).ok().and_then(Oid::parse) else {
            if mode == Discovery::BoardLookup {
                return Err(unavailable());
            }
            continue;
        };
        if !object_present_locally(&git, &tree_oid)? {
            if mode == Discovery::BoardLookup {
                if settings.var("BEAD_WORKSPACE").is_some() {
                    return Ok(Configuration::default());
                }
                return Err(Error::Config(format!(
                    "the tree for {name} is unavailable locally. Fetch the tree or set BEAD_WORKSPACE"
                )));
            }
            continue;
        }
        let ls = git
            .git([
                "ls-tree",
                "--full-tree",
                tree_oid.as_str(),
                "--",
                ".beadroll.json",
            ])
            .run()?;
        if !ls.success() || is_corruption_stderr(&ls.stderr) {
            return Err(Error::Git(ls.failed(&[OsStr::new("ls-tree")])));
        }
        let Some(blob_oid) = parse_ls_tree_blob(&ls.stdout) else {
            continue;
        };
        if !object_present_locally(&git, &blob_oid)? {
            return missing_committed_blob(settings, name);
        }
        let origin = format!("{name}:.beadroll.json");
        let data = match mode {
            Discovery::BoardLookup => local_config_blob(&git, &blob_oid, &origin)?,
            Discovery::Workspace => {
                let blob = git.git(["cat-file", "blob", blob_oid.as_str()]).run()?;
                if !blob.success() {
                    return Err(Error::Git(blob.failed(&[OsStr::new("cat-file")])));
                }
                blob.stdout
            }
        };
        return Configuration::read(&data).map_err(|error| Error::Config(error.message(&origin)));
    }
    Ok(Configuration::default())
}

// Older Git can report "bad object" for an existing ref whose commit is missing.
fn ref_is_absent(git: &Env, name: &str) -> Result<bool, Error> {
    let check = git.git(["rev-parse", "--verify", "--quiet", name]).run()?;
    if check.ended != Ended::Exit(1) || !check.stdout.is_empty() {
        return Ok(false);
    }
    // Both an unborn branch and a broken ref can fail verification silently.
    let target = git.git(["symbolic-ref", "--quiet", name]).run()?;
    Ok(if name == "HEAD" {
        target.success() && target.stdout.starts_with(b"refs/heads/")
    } else {
        target.ended == Ended::Exit(1)
    })
}

fn local_config_blob(git: &Env, oid: &Oid, origin: &str) -> Result<Vec<u8>, Error> {
    let mut objects = Objects::new(git);
    let read_error = |error| match error {
        ReadError::Cancelled => Error::Cancelled,
        ReadError::Timeout => Error::Timeout,
        _ => Error::Git(beadroll_git::Error::Failed {
            command: "cat-file".to_owned(),
            said: format!("could not read {origin} locally: {error}"),
        }),
    };
    let invalid = || Error::Config(format!("{origin} must refer directly to a Git blob"));
    let oversized = || {
        Error::Config(format!(
            "{origin} must be at most 64 KiB for local issue lookup"
        ))
    };
    // A typed cat-file read can peel a tag and return a different object from the one measured.
    let header = objects.header(oid.as_str()).map_err(read_error)?;
    if header.oid != *oid || header.kind != ObjectKind::Blob {
        return Err(invalid());
    }
    if header.exceeds(MAX_CONFIG_BYTES) {
        return Err(oversized());
    }
    match objects.get_bounded(oid, MAX_CONFIG_BYTES) {
        Ok(blob) if blob.oid == *oid && blob.kind == ObjectKind::Blob && blob.matches_name() => {
            Ok(blob.data)
        }
        Err(WalkError::TooLarge) => Err(oversized()),
        Err(WalkError::Read(error)) => Err(read_error(error)),
        _ => Err(invalid()),
    }
}

fn object_present_locally(git: &Env, oid: &Oid) -> Result<bool, Error> {
    let probe = git
        .git([
            "rev-list",
            "--no-walk",
            "--missing=print",
            oid.as_str(),
            "--",
        ])
        .run()?;
    if probe.killed() || is_corruption_stderr(&probe.stderr) {
        return Err(Error::Git(probe.failed(&[OsStr::new("rev-list")])));
    }
    if probe.success() {
        return Ok(!probe
            .stdout
            .split(|&b| b == b'\n')
            .any(|line| line.starts_with(b"?")));
    }
    if is_missing_oid_stderr(&probe.stderr, oid) {
        return Ok(false);
    }
    Err(Error::Git(probe.failed(&[OsStr::new("rev-list")])))
}

fn is_absent_tree_stderr(stderr: &[u8]) -> bool {
    is_absent_stderr(
        stderr,
        &[
            "not a valid object name",
            "not a tree object",
            "unable to read tree",
        ],
    )
}

fn is_absent_ref_stderr(stderr: &[u8]) -> bool {
    is_absent_stderr(
        stderr,
        &["bad revision", "unknown revision", "ambiguous argument"],
    )
}

fn parse_ls_tree_blob(stdout: &[u8]) -> Option<Oid> {
    let line = stdout.split(|&b| b == b'\n').next()?;
    let (meta, path) = std::str::from_utf8(line).ok()?.split_once('\t')?;
    if path != ".beadroll.json" {
        return None;
    }
    let mut parts = meta.split_whitespace();
    let _mode = parts.next()?;
    let kind = parts.next()?;
    let hex = parts.next()?;
    (kind == "blob").then(|| Oid::parse(hex)).flatten()
}

fn missing_blob_error(spec: &str) -> Error {
    Error::Config(format!(
        "{spec} is committed in this repository, but its blob is not available locally in this \
         partial clone; fetch it or set BEAD_WORKSPACE"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promisor_config_parser_matches_git_additive_and_numeric_boolean_rules() {
        assert!(!parse_promisor_config_null(
            b"remote.origin.promisor\nfalse\0"
        ));
        assert!(!parse_promisor_config_null(b"remote.origin.promisor\n\0"));
        assert!(!parse_promisor_config_null(b"remote.origin.promisor\n0\0"));
        assert!(parse_promisor_config_null(
            b"remote.origin.promisor\ntrue\0remote.origin.promisor\nfalse\0"
        ));
        assert!(parse_promisor_config_null(
            b"remote.Origin.promisor\ntrue\0remote.origin.promisor\nfalse\0"
        ));
        assert!(parse_promisor_config_null(b"remote.origin.promisor\n2\0"));
        assert!(parse_promisor_config_null(b"remote.origin.promisor\0"));
        assert!(parse_promisor_config_null(
            b"remote.my origin.partialclonefilter\n\0"
        ));
        assert!(parse_promisor_config_null(
            b"extensions.partialclone\norigin\0"
        ));
    }

    #[test]
    fn absence_requires_diagnostics_specific_to_the_probe_and_no_other_errors() {
        let revision =
            b"trace: reading config\n  FATAL: ambiguous argument HEAD\nerror: missing object\n";
        assert!(is_absent_ref_stderr(revision));
        assert!(!is_absent_tree_stderr(revision));
        let tree = b"Error: unable to read tree\nfatal: bad object HEAD\n";
        assert!(is_absent_tree_stderr(tree));
        assert!(!is_absent_ref_stderr(tree));
        for stderr in [
            b"trace: missing object\n".as_slice(),
            b"fatal: bad object HEAD\nerror: unable to read config\n",
            b"error: missing object\nfatal: bad object header\n",
        ] {
            assert!(!is_absent_tree_stderr(stderr));
            assert!(!is_absent_ref_stderr(stderr));
        }
    }

    #[test]
    fn committed_probe_classifiers_separate_absent_objects_from_operational_errors() {
        assert!(is_absent_tree_stderr(
            b"fatal: Not a valid object name HEAD\n"
        ));
        assert!(is_absent_tree_stderr(b"fatal: not a tree object\n"));
        assert!(!is_absent_tree_stderr(
            b"fatal: global 'literal' pathspec setting is incompatible with all other global pathspec settings\n"
        ));
        assert!(!is_absent_tree_stderr(
            b"error: bad object header\nfatal: not a tree object\n"
        ));
        assert!(!is_absent_tree_stderr(
            b"error: object directory /missing/objects does not exist\nfatal: not a tree object\n"
        ));
        assert!(is_absent_ref_stderr(
            b"fatal: bad revision 'refs/remotes/origin/HEAD'\n"
        ));
        assert!(!is_absent_ref_stderr(b"fatal: unable to read config\n"));
        assert!(!is_absent_ref_stderr(
            b"error: object directory /missing/objects does not exist\nfatal: bad revision 'HEAD'\n"
        ));
    }
}
