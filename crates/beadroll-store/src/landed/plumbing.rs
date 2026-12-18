use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;

use beadroll_git::{Env, Oid};

use crate::error::Error;
use crate::place::{lines, revision_input};

pub(super) const UNKNOWN_PASSED_OVER: &str = "--ignore-missing";

pub(super) const NO_FETCH_PRINT: &str = "--missing=print";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbePolicy {
    BestEffort,
    PropagateErrors,
}

pub(crate) fn is_diagnostic_line(line: &str) -> bool {
    let lower = line.trim_start().to_ascii_lowercase();
    lower.starts_with("error:") || lower.starts_with("fatal:")
}

pub(crate) fn is_corruption_stderr(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    text.lines().any(|line| {
        if !is_diagnostic_line(line) {
            return false;
        }
        let lower = line.trim_start().to_ascii_lowercase();
        lower.contains("corrupt")
            || lower.contains("inflate")
            || lower.contains("checksum")
            || lower.contains("packfile")
            || lower.contains("sha1 mismatch")
            || lower.contains("sha256 mismatch")
            || lower.contains("hash mismatch")
            || lower.contains("wrong type")
            || lower.contains("not a commit")
            || lower.contains("unknown object type")
            || lower.contains("object file")
            || lower.contains("object directory")
            || lower.contains("bad object header")
            || lower.contains("unable to unpack")
            || lower.contains("garbage at end of loose object")
            || lower.contains("bad packed object")
            || lower.contains("pack has bad object")
            || lower.contains("failed to read delta base")
            || lower.contains("cannot read existing object info")
            || lower.contains("unable to mmap")
            || lower.contains("invalid object")
            || lower.contains("bogus commit object")
            || lower.contains("bad tree pointer")
            || lower.contains("bad parents in commit")
            || lower.contains("permission denied")
            || lower.contains("i/o error")
            || lower.contains("input/output error")
            || lower.contains("operation not permitted")
    })
}

fn is_missing_object_line(line: &str) -> bool {
    if !is_diagnostic_line(line) {
        return false;
    }
    let lower = line.trim_start().to_ascii_lowercase();
    lower.contains("failed to traverse parents of commit")
        || lower.contains("could not read ")
        || lower.contains("cannot read commit object ")
        || lower.contains("missing commit")
        || lower.contains("missing object")
        || lower.contains("promisor remote")
        || lower.contains("lazy fetch")
        || lower.contains("failed to fetch")
}

pub(crate) fn is_missing_object_stderr(stderr: &[u8]) -> bool {
    if is_corruption_stderr(stderr) {
        return false;
    }
    let text = String::from_utf8_lossy(stderr);
    let mut saw_missing = false;
    for line in text.lines() {
        if !is_diagnostic_line(line) {
            continue;
        }
        if is_missing_object_line(line) {
            saw_missing = true;
        } else {
            return false;
        }
    }
    saw_missing
}

pub(crate) fn all_diagnostics_are_missing_object(stderr: &[u8]) -> bool {
    if is_corruption_stderr(stderr) {
        return false;
    }
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .filter(|line| is_diagnostic_line(line))
        .all(is_missing_object_line)
}

pub(crate) fn is_missing_oid_stderr(stderr: &[u8], oid: &Oid) -> bool {
    if is_corruption_stderr(stderr) {
        return false;
    }
    let text = String::from_utf8_lossy(stderr);
    let hex = oid.as_str();
    let bad_object = format!("bad object {hex}");
    let could_not_read = format!("could not read {hex}");
    let cannot_read = format!("cannot read commit object {hex}");
    let mut saw_missing = false;
    for line in text.lines() {
        if !is_diagnostic_line(line) {
            continue;
        }
        let lower = line.trim_start().to_ascii_lowercase();
        let matches = lower.contains(&bad_object)
            || lower.contains(&could_not_read)
            || lower.contains(&cannot_read)
            || (lower.contains(hex)
                && (lower.contains("promisor remote")
                    || lower.contains("lazy fetch")
                    || lower.contains("failed to fetch")));
        if matches {
            saw_missing = true;
        } else {
            return false;
        }
    }
    saw_missing
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WalkCompleteness {
    Complete,
    Incomplete,
}

pub(super) struct ParsedWalk<'a> {
    pub(super) lines: Vec<&'a [u8]>,
    pub(super) completeness: WalkCompleteness,
}

pub(super) fn parse_walk(stdout: &[u8]) -> ParsedWalk<'_> {
    let mut out = Vec::new();
    let mut completeness = WalkCompleteness::Complete;
    for line in lines(stdout) {
        if line.starts_with(b"?") {
            completeness = WalkCompleteness::Incomplete;
        } else {
            out.push(line);
        }
    }
    ParsedWalk {
        lines: out,
        completeness,
    }
}

pub(super) enum RefScan {
    Found(HashMap<String, Oid>),
    Unavailable,
}

pub(super) fn scan_refs(
    git: &Env,
    prefixes: &[&str],
    wanted: &HashSet<String>,
) -> Result<RefScan, Error> {
    scan_refs_with(git, prefixes, wanted, ProbePolicy::BestEffort)
}

fn scan_refs_with(
    git: &Env,
    prefixes: &[&str],
    wanted: &HashSet<String>,
    policy: ProbePolicy,
) -> Result<RefScan, Error> {
    let mut ask = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
    ask.extend_from_slice(prefixes);
    let out = git.git(ask).run()?;
    if !out.success() {
        return match policy {
            ProbePolicy::BestEffort => Ok(RefScan::Unavailable),
            ProbePolicy::PropagateErrors => {
                Err(Error::Git(out.failed(&[OsStr::new("for-each-ref")])))
            }
        };
    }
    let mut found = HashMap::new();
    for line in lines(&out.stdout) {
        let Ok(text) = std::str::from_utf8(line) else {
            continue;
        };
        let Some((hex, refname)) = text.split_once(' ') else {
            continue;
        };
        if wanted.contains(refname)
            && let Some(oid) = Oid::parse(hex)
        {
            found.insert(refname.to_owned(), oid);
        }
    }
    Ok(RefScan::Found(found))
}

pub(super) fn known_local_commits(
    git: &Env,
    asked: &[&Oid],
) -> Result<Option<HashSet<Vec<u8>>>, Error> {
    known_local_commits_with(git, asked, ProbePolicy::BestEffort)
}

fn known_local_commits_with(
    git: &Env,
    asked: &[&Oid],
    policy: ProbePolicy,
) -> Result<Option<HashSet<Vec<u8>>>, Error> {
    if asked.is_empty() {
        return Ok(Some(HashSet::new()));
    }
    let names = revision_input([], asked.iter().copied());
    let ask = [
        "rev-list",
        "--no-walk",
        UNKNOWN_PASSED_OVER,
        NO_FETCH_PRINT,
        "--stdin",
    ];
    let out = git.git(ask).input(names).run()?;
    if out.success() {
        if policy == ProbePolicy::PropagateErrors && is_corruption_stderr(&out.stderr) {
            return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
        }
        let parsed = parse_walk(&out.stdout);
        let known: HashSet<Vec<u8>> = parsed.lines.into_iter().map(<[u8]>::to_vec).collect();
        if policy == ProbePolicy::PropagateErrors {
            reject_local_non_commit_tips(git, asked, &known)?;
        }
        return Ok(Some(known));
    }
    if policy == ProbePolicy::BestEffort {
        return Ok(None);
    }
    if out.killed() || !is_missing_object_stderr(&out.stderr) {
        return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
    }
    if asked.len() == 1 {
        let known = HashSet::new();
        reject_local_non_commit_tips(git, asked, &known)?;
        return Ok(Some(known));
    }
    let mut known = HashSet::new();
    for oid in asked {
        let single = git
            .git([
                "rev-list",
                "--no-walk",
                UNKNOWN_PASSED_OVER,
                NO_FETCH_PRINT,
                oid.as_str(),
                "--",
            ])
            .run()?;
        if single.success() {
            if is_corruption_stderr(&single.stderr) {
                return Err(Error::Git(single.failed(&[OsStr::new("rev-list")])));
            }
            known.extend(
                parse_walk(&single.stdout)
                    .lines
                    .into_iter()
                    .map(<[u8]>::to_vec),
            );
        } else if single.killed() || !is_missing_object_stderr(&single.stderr) {
            return Err(Error::Git(single.failed(&[OsStr::new("rev-list")])));
        }
    }
    reject_local_non_commit_tips(git, asked, &known)?;
    Ok(Some(known))
}

fn reject_local_non_commit_tips(
    git: &Env,
    asked: &[&Oid],
    known: &HashSet<Vec<u8>>,
) -> Result<(), Error> {
    for oid in asked {
        if known.contains(oid.as_str().as_bytes()) {
            continue;
        }
        let check = git
            .git(["rev-list", "--no-walk", NO_FETCH_PRINT, oid.as_str(), "--"])
            .run()?;
        if check.killed() || is_corruption_stderr(&check.stderr) {
            return Err(Error::Git(check.failed(&[OsStr::new("rev-list")])));
        }
        if check.success() {
            let missing_self = lines(&check.stdout)
                .any(|line| line.strip_prefix(b"?") == Some(oid.as_str().as_bytes()));
            if !missing_self {
                return Err(Error::Git(beadroll_git::Error::Failed {
                    command: "rev-list".to_owned(),
                    said: format!("default branch ref points to non-commit object {oid}"),
                }));
            }
        } else if !is_missing_oid_stderr(&check.stderr, oid) {
            return Err(Error::Git(check.failed(&[OsStr::new("rev-list")])));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TipResolution {
    RequireAll,
    AvailableOnly,
}

pub(super) struct ResolvedRefs {
    pub(super) refs: Vec<(String, Oid)>,
    pub(super) completeness: WalkCompleteness,
}

pub(super) fn resolve_ref_commits(
    git: &Env,
    refs: &[String],
) -> Result<Option<Vec<(String, Oid)>>, Error> {
    Ok(resolve_ref_tips(
        git,
        refs,
        TipResolution::RequireAll,
        ProbePolicy::BestEffort,
    )?
    .map(|resolved| resolved.refs))
}

pub(super) fn resolve_ref_tips(
    git: &Env,
    refs: &[String],
    mode: TipResolution,
    policy: ProbePolicy,
) -> Result<Option<ResolvedRefs>, Error> {
    if refs.is_empty() {
        return Ok(None);
    }
    let wanted: HashSet<String> = refs.iter().cloned().collect();
    let RefScan::Found(scanned) =
        scan_refs_with(git, &["refs/heads", "refs/remotes/origin"], &wanted, policy)?
    else {
        return Ok(None);
    };
    let mut completeness = WalkCompleteness::Complete;
    let mut resolved = Vec::with_capacity(refs.len());
    for target in refs {
        match scanned.get(target) {
            Some(oid) => resolved.push((target.clone(), oid.clone())),
            None if mode == TipResolution::RequireAll => return Ok(None),
            None => completeness = WalkCompleteness::Incomplete,
        }
    }
    if resolved.is_empty() {
        return Ok(None);
    }
    let oids: Vec<&Oid> = resolved.iter().map(|(_, oid)| oid).collect();
    let Some(known) = known_local_commits_with(git, &oids, policy)? else {
        return Ok(None);
    };
    let mut available = Vec::with_capacity(resolved.len());
    for (target, oid) in resolved {
        if known.contains(oid.as_str().as_bytes()) {
            available.push((target, oid));
        } else if mode == TipResolution::RequireAll {
            return Ok(None);
        } else {
            completeness = WalkCompleteness::Incomplete;
        }
    }
    Ok((!available.is_empty()).then_some(ResolvedRefs {
        refs: available,
        completeness,
    }))
}

pub(super) fn count_ahead(git: &Env, tips: &[Oid], oid: &Oid) -> Result<Option<u64>, Error> {
    let input = revision_input(tips.iter().map(|tip| tip.as_str().as_bytes()), [oid]);
    let ask = ["rev-list", "--count", NO_FETCH_PRINT, "--stdin"];
    let out = git.git(ask).input(input).run()?;
    if !out.success() {
        return Ok(None);
    }
    let parsed = parse_walk(&out.stdout);
    if parsed.completeness != WalkCompleteness::Complete || parsed.lines.len() != 1 {
        return Ok(None);
    }
    let text = parsed
        .lines
        .first()
        .and_then(|line| std::str::from_utf8(line).ok());
    Ok(text.and_then(|s| s.parse::<u64>().ok()))
}

pub(super) fn is_ancestor_of(
    git: &Env,
    ancestor: &Oid,
    descendant: &Oid,
) -> Result<Option<bool>, Error> {
    if ancestor == descendant {
        return Ok(Some(true));
    }
    let input = revision_input([descendant.as_str().as_bytes()], [ancestor]);
    let ask = ["rev-list", "--max-count=1", NO_FETCH_PRINT, "--stdin"];
    let out = git.git(ask).input(input).run()?;
    if !out.success() {
        return Ok(None);
    }
    let parsed = parse_walk(&out.stdout);
    if parsed.completeness != WalkCompleteness::Complete {
        return Ok(None);
    }
    Ok(Some(parsed.lines.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_corruption_classifiers_anchor_to_error_and_fatal_lines() {
        assert!(!is_missing_object_stderr(
            b"12:00:00 trace: built-in: git rev-list /tmp/missing object/repo\nfatal: other error\n"
        ));
        assert!(is_missing_object_stderr(
            b"fatal: cannot read commit object 0123456789012345678901234567890123456789\n"
        ));
        assert!(is_corruption_stderr(
            b"error: bad object header\nerror: Could not read 0123456789012345678901234567890123456789\n"
        ));
        assert!(!is_missing_object_stderr(
            b"error: bad object header\nerror: Could not read 0123456789012345678901234567890123456789\n"
        ));
        let oid = Oid::parse(&"1".repeat(40)).unwrap();
        let other = Oid::parse(&"2".repeat(40)).unwrap();
        assert!(is_missing_oid_stderr(
            format!("fatal: bad object {oid}\n").as_bytes(),
            &oid
        ));
        assert!(!is_missing_oid_stderr(
            format!("fatal: bad object {other}\n").as_bytes(),
            &oid
        ));
        assert!(!is_missing_oid_stderr(
            format!("error: bad object header\nfatal: bad object {oid}\n").as_bytes(),
            &oid
        ));
        assert!(!is_missing_oid_stderr(
            format!("fatal: promisor remote failed for {other}\n").as_bytes(),
            &oid
        ));
        assert!(!is_missing_object_stderr(
            b"error: object directory /missing/objects does not exist\nerror: Could not read 0123456789012345678901234567890123456789\n"
        ));
        assert!(!all_diagnostics_are_missing_object(
            b"fatal: out of memory\n"
        ));
        assert!(all_diagnostics_are_missing_object(b""));
    }
}
