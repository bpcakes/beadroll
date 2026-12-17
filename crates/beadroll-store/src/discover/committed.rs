use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::configuration::Configuration;
use beadroll_git::{Ended, Git, ObjectKind, Oid, Output, batch_answers, strip_text_bytes};

use crate::error::Error;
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
    let mut proc = answer?;
    if no_lazy_fetch(settings) && proc.ended == Ended::Exit(129) {
        if has_promisor_remote(settings)? {
            return offline_committed_config(settings);
        }
        proc = settings
            .git
            .git(["cat-file", "--batch"])
            .input(committed_input())
            .run()?;
    }
    let out: &[u8] = if proc.success() { &proc.stdout } else { b"" };
    let answers = batch_answers(out, COMMITTED_REFS.len());
    let mut promisor: Option<bool> = None;
    for (name, answer) in COMMITTED_REFS.iter().zip(answers) {
        if let Some(object) = answer {
            if object.kind == ObjectKind::Blob {
                let origin = format!("{name}:.beadroll.json");
                return Configuration::read(&object.data)
                    .map_err(|error| Error::Config(error.message(&origin)));
            }
            continue;
        }
        if no_lazy_fetch(settings) && settings.var("BEAD_WORKSPACE").is_none() {
            let is_promisor = match promisor {
                Some(known) => known,
                None => {
                    let known = has_promisor_remote(settings)?;
                    promisor = Some(known);
                    known
                }
            };
            if is_promisor {
                let spec = format!("{name}:.beadroll.json");
                let present = settings
                    .git
                    .git(["--no-lazy-fetch", "rev-parse", "--verify", "-q", &spec])
                    .run()?;
                if present.success() {
                    return Err(missing_blob_error(&spec));
                }
            }
        }
    }
    Ok(Configuration::default())
}

fn has_promisor_remote(settings: &Settings) -> Result<bool, Error> {
    let out = settings
        .git
        .git(["config", "--get-regexp", PROMISOR_KEYS])
        .run()?;
    if out.ended == Ended::Exit(1) {
        return Ok(false);
    }
    if !out.success() {
        return Err(Error::Git(out.failed(&[OsStr::new("config")])));
    }
    Ok(parse_promisor_config(&out.stdout))
}

fn parse_promisor_config(stdout: &[u8]) -> bool {
    let mut enabled: BTreeMap<String, bool> = BTreeMap::new();
    for line in stdout.split(|&b| b == b'\n') {
        let line = strip_text_bytes(line);
        if line.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(line) else {
            continue;
        };
        let (key, value) = match text.split_once(' ') {
            Some((k, v)) => (k, Some(v.trim())),
            None => (text, None),
        };
        let key_lower = key.to_ascii_lowercase();
        let active = if key_lower.ends_with(".promisor") {
            value.is_none_or(is_git_truthy)
        } else {
            value.is_some_and(|v| !v.is_empty())
        };
        enabled.insert(key_lower, active);
    }
    enabled.values().any(|&v| v)
}

fn is_git_truthy(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

fn offline_committed_config(settings: &Settings) -> Result<Configuration, Error> {
    for name in COMMITTED_REFS {
        let tree_out = settings
            .git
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
        if !tree_out.success() {
            continue;
        }
        let tree_line = strip_text_bytes(&tree_out.stdout);
        let Some(tree_oid) = std::str::from_utf8(tree_line).ok().and_then(Oid::parse) else {
            continue;
        };
        if !object_present_locally(settings, &tree_oid)? {
            continue;
        }
        let ls = settings
            .git
            .git(["ls-tree", tree_oid.as_str(), "--", ".beadroll.json"])
            .run()?;
        if !ls.success() {
            continue;
        }
        let Some(blob_oid) = parse_ls_tree_blob(&ls.stdout) else {
            continue;
        };
        if !object_present_locally(settings, &blob_oid)? {
            if settings.var("BEAD_WORKSPACE").is_none() {
                return Err(missing_blob_error(&format!("{name}:.beadroll.json")));
            }
            return Ok(Configuration::default());
        }
        let blob = settings
            .git
            .git(["cat-file", "blob", blob_oid.as_str()])
            .run()?;
        if blob.success() {
            let origin = format!("{name}:.beadroll.json");
            return Configuration::read(&blob.stdout)
                .map_err(|error| Error::Config(error.message(&origin)));
        }
    }
    Ok(Configuration::default())
}

fn object_present_locally(settings: &Settings, oid: &Oid) -> Result<bool, Error> {
    let probe = settings
        .git
        .git(["rev-list", "--no-walk", "--missing=print", oid.as_str()])
        .run()?;
    if !probe.success() {
        return Ok(false);
    }
    Ok(!probe
        .stdout
        .split(|&b| b == b'\n')
        .any(|line| line.starts_with(b"?")))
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
    fn promisor_config_parser_handles_false_overrides_and_partial_clone_filter() {
        assert!(!parse_promisor_config(b"remote.origin.promisor false\n"));
        assert!(!parse_promisor_config(
            b"remote.origin.promisor true\nremote.origin.promisor false\n"
        ));
        assert!(parse_promisor_config(b"remote.origin.promisor true\n"));
        assert!(parse_promisor_config(b"remote.origin.promisor\n"));
        assert!(parse_promisor_config(
            b"remote.origin.partialclonefilter blob:none\n"
        ));
        assert!(parse_promisor_config(b"extensions.partialclone origin\n"));
    }
}
