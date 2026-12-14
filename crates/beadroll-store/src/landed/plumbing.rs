use std::collections::{HashMap, HashSet};

use beadroll_git::{Env, Oid};

use crate::error::Error;
use crate::place::{lines, revision_input};

pub(super) const UNKNOWN_PASSED_OVER: &str = "--ignore-missing";

pub(super) const NO_FETCH_PRINT: &str = "--missing=print";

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
    let mut ask = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
    ask.extend_from_slice(prefixes);
    let out = git.git(ask).run()?;
    if !out.success() {
        return Ok(RefScan::Unavailable);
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
    if !out.success() {
        return Ok(None);
    }
    let parsed = parse_walk(&out.stdout);
    Ok(Some(parsed.lines.into_iter().map(<[u8]>::to_vec).collect()))
}

pub(super) fn resolve_ref_commits(
    git: &Env,
    refs: &[String],
) -> Result<Option<Vec<(String, Oid)>>, Error> {
    if refs.is_empty() {
        return Ok(None);
    }
    let wanted: HashSet<String> = refs.iter().cloned().collect();
    let RefScan::Found(scanned) = scan_refs(git, &["refs/heads", "refs/remotes/origin"], &wanted)?
    else {
        return Ok(None);
    };
    let mut resolved = Vec::with_capacity(refs.len());
    for target in refs {
        let Some(oid) = scanned.get(target) else {
            return Ok(None);
        };
        resolved.push((target.clone(), oid.clone()));
    }
    let oids: Vec<&Oid> = resolved.iter().map(|(_, oid)| oid).collect();
    let Some(known) = known_local_commits(git, &oids)? else {
        return Ok(None);
    };
    if resolved
        .iter()
        .any(|(_, oid)| !known.contains(oid.as_str().as_bytes()))
    {
        return Ok(None);
    }
    Ok(Some(resolved))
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
