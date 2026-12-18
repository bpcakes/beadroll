use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use beadroll_core::configuration::WhereCapture;
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Ended, Env, Fact, HeadAnswers, ObjectFormat, Oid, Output, head_and_branch};

use crate::error::Error;
use crate::settings::Settings;
use crate::workspace::Workspace;

pub fn current_branch(settings: &Settings) -> Option<String> {
    let out = settings
        .git
        .git(["symbolic-ref", "--short", "-q", "HEAD"])
        .run()
        .ok()?;
    if !out.success() {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let name = beadroll_core::text::strip(text);
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn capture_where(ws: &Workspace) -> Result<Option<Value>, Error> {
    if ws.config.where_capture() == Some(WhereCapture::Disabled) {
        return Ok(None);
    }
    let HeadAnswers { head, branch } = head_and_branch(&ws.settings.git)?;
    let (true, Some(branch)) = (head.success(), branch) else {
        return Ok(None);
    };
    let branch = std::str::from_utf8(&branch.stdout)
        .map(|text| beadroll_core::text::strip(text).to_owned())
        .unwrap_or_default();
    let Some(commit) = Oid::from_bytes(beadroll_core::text::strip_bytes(&head.stdout)) else {
        return Ok(None);
    };
    let branch = if branch.is_empty() || branch == "HEAD" {
        Value::Null
    } else {
        Value::from(branch)
    };
    let place = Fields::new()
        .with("branch", branch)
        .with("commit", commit.as_str())
        .into_value();
    Ok(Some(place))
}

pub fn merged_into_default(
    settings: &Settings,
    commits: &[&str],
) -> Result<Vec<Option<bool>>, Error> {
    let git = &settings.git;
    let asked: BTreeSet<&str> = (commits.iter().copied())
        .filter(|commit| {
            (4..=64).contains(&commit.len()) && beadroll_core::text::is_lower_hex(commit.as_bytes())
        })
        .collect();
    let mut answers: HashMap<&str, Option<bool>> = HashMap::new();
    let refs = if asked.is_empty() {
        Vec::new()
    } else {
        default_refs(git)?
    };
    if !refs.is_empty() {
        let (named, other): (Vec<&str>, Vec<&str>) = asked
            .into_iter()
            .partition(|commit| Oid::is_hex(commit.as_bytes()));
        let mut alone = match named.len() {
            0 | 1 => named,
            _ => screened(git, &refs, named, &mut answers)?,
        };
        alone.extend(other);
        for commit in alone {
            answers.insert(commit, ancestor_of_any(git, &refs, commit)?);
        }
    }
    Ok((commits.iter())
        .map(|commit| answers.get(commit).copied().flatten())
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaultRefProbe {
    BestEffort,
    PropagateErrors,
}

pub(crate) fn default_refs(git: &Env) -> Result<Vec<String>, Error> {
    default_refs_with(git, DefaultRefProbe::BestEffort)
}

pub(crate) fn default_refs_checked(git: &Env) -> Result<Vec<String>, Error> {
    default_refs_with(git, DefaultRefProbe::PropagateErrors)
}

pub(crate) fn with_c_locale(git: &Env) -> Result<Env, Error> {
    let mut vars = git.vars().clone();
    vars.insert(OsString::from("LC_ALL"), OsString::from("C"));
    Ok(git.with_vars(vars)?)
}

fn check_ref_probe(
    out: &Output,
    command: &str,
    candidate: Option<&str>,
    mode: DefaultRefProbe,
) -> Result<(), Error> {
    if mode == DefaultRefProbe::BestEffort {
        return Ok(());
    }
    if out.killed() {
        return Err(Error::Git(out.failed(&[OsStr::new(command)])));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let broken_candidate = candidate.is_some_and(|name| {
        let needle = format!("ignoring broken ref {name}").to_ascii_lowercase();
        stderr.lines().any(|line| {
            let lower = line.trim().to_ascii_lowercase();
            (lower.starts_with("warning:")
                || lower.starts_with("error:")
                || lower.starts_with("fatal:"))
                && lower
                    .strip_suffix(&needle)
                    .is_some_and(|prefix| prefix.ends_with(' ') || prefix.ends_with(':'))
        })
    });
    if broken_candidate {
        return Err(Error::Git(out.failed(&[OsStr::new(command)])));
    }
    if out.success() {
        return Ok(());
    }
    let mut has_error_diag = false;
    let mut not_a_repo = false;
    for line in stderr.lines() {
        let lower = line.trim_start().to_ascii_lowercase();
        if lower.starts_with("fatal:") && lower.contains("not a git repository") {
            not_a_repo = true;
        } else if lower.starts_with("error:") || lower.starts_with("fatal:") {
            has_error_diag = true;
        }
    }
    if (out.ended == Ended::Exit(1) && !has_error_diag)
        || (out.ended == Ended::Exit(128) && not_a_repo && !has_error_diag)
    {
        Ok(())
    } else {
        Err(Error::Git(out.failed(&[OsStr::new(command)])))
    }
}

fn default_refs_with(git: &Env, mode: DefaultRefProbe) -> Result<Vec<String>, Error> {
    let mut names: Vec<String> = Vec::new();
    let head = git
        .git(["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
        .run()?;
    check_ref_probe(
        &head,
        "symbolic-ref",
        Some("refs/remotes/origin/HEAD"),
        mode,
    )?;
    if head.success() {
        let full =
            String::from_utf8_lossy(beadroll_core::text::strip_bytes(&head.stdout)).into_owned();
        names.push(
            full.strip_prefix("refs/remotes/origin/")
                .map_or(full.clone(), str::to_owned),
        );
    }
    for name in ["main", "master"] {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    for name in names {
        let mut refs = Vec::new();
        for candidate in [
            format!("refs/remotes/origin/{name}"),
            format!("refs/heads/{name}"),
        ] {
            let probe = git
                .git(["rev-parse", "--verify", "-q", candidate.as_str()])
                .run()?;
            check_ref_probe(&probe, "rev-parse", Some(candidate.as_str()), mode)?;
            if probe.success() {
                refs.push(candidate);
            }
        }
        if !refs.is_empty() {
            return Ok(refs);
        }
    }
    Ok(Vec::new())
}

pub(crate) const WALKED_PER_COMMIT: usize = 1_000;

pub(crate) fn revision_input<'a>(
    excluded: impl IntoIterator<Item = &'a [u8]>,
    included: impl IntoIterator<Item = &'a Oid>,
) -> Vec<u8> {
    let mut input = Vec::new();
    for tip in excluded {
        input.push(b'^');
        input.extend_from_slice(tip);
        input.push(b'\n');
    }
    for commit in included {
        input.extend_from_slice(commit.as_str().as_bytes());
        input.push(b'\n');
    }
    input
}

pub(crate) fn bounded_history(
    git: &Env,
    starts: &[impl ToString],
    bound: usize,
) -> Result<Output, Error> {
    let mut walk = vec![
        "rev-list".to_owned(),
        format!("--max-count={bound}"),
        "--missing=print".to_owned(),
    ];
    walk.extend(starts.iter().map(ToString::to_string));
    walk.push("--".to_owned());
    Ok(git.git(walk).run()?)
}

pub(crate) fn history_contains(
    listed: &HashSet<&[u8]>,
    bound: usize,
    commit: &Oid,
) -> Option<bool> {
    if listed.contains(commit.as_str().as_bytes()) {
        Some(true)
    } else {
        (!listed.is_empty() && listed.len() < bound).then_some(false)
    }
}

fn screened<'c>(
    git: &Env,
    refs: &[String],
    named: Vec<&'c str>,
    answers: &mut HashMap<&'c str, Option<bool>>,
) -> Result<Vec<&'c str>, Error> {
    let input: String = (named.iter())
        .map(|name| format!("{name}^{{commit}}\n"))
        .collect();
    let peeled = (git.git(["cat-file", "--batch-check=%(objectname)"]))
        .input(input)
        .run()?;
    let commits: Vec<Option<Oid>> = lines(&peeled.stdout).map(Oid::from_bytes).collect();
    if !peeled.success() || commits.len() != named.len() {
        return Ok(named);
    }
    let input = revision_input(refs.iter().map(String::as_bytes), commits.iter().flatten());
    let listed = git.git(["rev-list", "--stdin"]).input(input).run()?;
    if !listed.success() {
        return Ok(named);
    }
    let listed: HashSet<&[u8]> = lines(&listed.stdout).collect();
    let mut unsure = Vec::new();
    for (name, commit) in named.into_iter().zip(commits) {
        match commit {
            Some(commit) if listed.contains(commit.as_str().as_bytes()) => {
                unsure.push((name, commit))
            }
            Some(_) => {
                answers.insert(name, Some(true));
            }
            None => {
                answers.insert(name, None);
            }
        }
    }
    if unsure.is_empty() {
        return Ok(Vec::new());
    }
    let bound = WALKED_PER_COMMIT * unsure.len();
    let history = bounded_history(git, refs, bound)?;
    if !history.success() {
        return Ok(unsure.into_iter().map(|(name, _)| name).collect());
    }
    let mut walked: HashSet<&[u8]> = HashSet::new();
    let mut complete = true;
    for line in lines(&history.stdout) {
        if line.starts_with(b"?") {
            complete = false;
        } else {
            walked.insert(line);
        }
    }
    let mut alone = Vec::new();
    for (name, commit) in unsure {
        if complete && let Some(answer) = history_contains(&walked, bound, &commit) {
            answers.insert(name, Some(answer));
        } else if walked.contains(commit.as_str().as_bytes()) {
            answers.insert(name, Some(true));
        } else {
            alone.push(name);
        }
    }
    Ok(alone)
}

pub(crate) fn lines(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

fn ancestor_of_any(git: &Env, refs: &[String], commit: &str) -> Result<Option<bool>, Error> {
    let mut codes = Vec::new();
    for target in refs {
        let ask = [
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            commit,
            target,
        ];
        codes.push(git.git(ask).run()?.ended);
    }
    Ok(if codes.contains(&Ended::Exit(0)) {
        Some(true)
    } else if codes.contains(&Ended::Exit(1)) {
        Some(false)
    } else {
        None
    })
}

pub fn object_format(settings: &Settings) -> Result<Option<ObjectFormat>, Error> {
    let probe = settings.fact(Fact::ObjectFormat)?;
    Ok(if probe.success() {
        ObjectFormat::parse(&probe.stdout_text())
    } else {
        None
    })
}

pub fn recent_commits(settings: &Settings, commit: &Oid, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(git) = settings.git_without_lazy_fetch() else {
        return Vec::new();
    };
    let count = limit.to_string();
    let Ok(out) = git
        .git([
            "log",
            "--no-show-signature",
            "--format=%h %s",
            "-n",
            &count,
            "--end-of-options",
            commit.as_str(),
        ])
        .run()
    else {
        return Vec::new();
    };
    if !out.success() {
        return Vec::new();
    }
    out.stdout_text()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_nonempty_walk_below_its_bound_rules_a_commit_out() {
        let commit = Oid::parse(&"a".repeat(40)).unwrap();
        let mut listed = HashSet::new();
        assert_eq!(history_contains(&listed, 2, &commit), None);
        listed.insert(b"other".as_slice());
        assert_eq!(history_contains(&listed, 1, &commit), None);
        assert_eq!(history_contains(&listed, 2, &commit), Some(false));
        listed.insert(commit.as_str().as_bytes());
        assert_eq!(history_contains(&listed, 2, &commit), Some(true));
    }

    #[test]
    fn ref_probe_anchors_broken_ref_and_absent_repo_diagnostics() {
        let make = |ended, stderr: &[u8]| Output {
            ended,
            stdout: Vec::new(),
            stderr: stderr.to_vec(),
        };
        let trace_spoof = make(
            Ended::Exit(128),
            b"{\"event\":\"def_param\",\"value\":\"not a git repository\"}\nfatal: bad config\n",
        );
        assert!(
            check_ref_probe(
                &trace_spoof,
                "rev-parse",
                Some("refs/heads/main"),
                DefaultRefProbe::PropagateErrors
            )
            .is_err()
        );
        let trace_broken_spoof = make(
            Ended::Exit(1),
            b"{\"event\":\"def_param\",\"value\":\"ignoring broken ref refs/heads/main\"}\n",
        );
        assert!(
            check_ref_probe(
                &trace_broken_spoof,
                "rev-parse",
                Some("refs/heads/main"),
                DefaultRefProbe::PropagateErrors
            )
            .is_ok()
        );
        let broken_even_on_zero = make(
            Ended::Exit(0),
            b"warning: ignoring broken ref refs/heads/main\n",
        );
        assert!(
            check_ref_probe(
                &broken_even_on_zero,
                "rev-parse",
                Some("refs/heads/main"),
                DefaultRefProbe::PropagateErrors
            )
            .is_err()
        );
        let sibling_broken = make(
            Ended::Exit(0),
            b"warning: ignoring broken ref refs/heads/main-backup\n",
        );
        assert!(
            check_ref_probe(
                &sibling_broken,
                "rev-parse",
                Some("refs/heads/main"),
                DefaultRefProbe::PropagateErrors
            )
            .is_ok()
        );
        let absent_repo = make(Ended::Exit(128), b"fatal: not a git repository\n");
        assert!(
            check_ref_probe(
                &absent_repo,
                "rev-parse",
                Some("refs/heads/main"),
                DefaultRefProbe::PropagateErrors
            )
            .is_ok()
        );
    }
}
