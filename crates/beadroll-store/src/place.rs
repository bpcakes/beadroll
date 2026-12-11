use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::configuration::WhereCapture;
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Ended, Env, Fact, HeadAnswers, head_and_branch, is_object_name};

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
    let commit = String::from_utf8_lossy(&head.stdout);
    if !is_object_name(beadroll_core::text::strip(&commit).as_bytes()) {
        return Ok(None);
    }
    let branch = if branch.is_empty() || branch == "HEAD" {
        Value::Null
    } else {
        Value::from(branch)
    };
    let place = Fields::new()
        .with("branch", branch)
        .with("commit", beadroll_core::text::strip(&commit))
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
            .partition(|commit| is_object_name(commit.as_bytes()));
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

pub(crate) fn default_refs(git: &Env) -> Result<Vec<String>, Error> {
    let mut names: Vec<String> = Vec::new();
    let head = git
        .git(["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
        .run()?;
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
            if git
                .git(["rev-parse", "--verify", "-q", candidate.as_str()])
                .run()?
                .success()
            {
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
    let commits: Vec<Option<&[u8]>> = (lines(&peeled.stdout))
        .map(|line| is_object_name(line).then_some(line))
        .collect();
    if !peeled.success() || commits.len() != named.len() {
        return Ok(named);
    }
    let mut input: Vec<u8> = (refs.iter())
        .flat_map(|target| format!("^{target}\n").into_bytes())
        .collect();
    for commit in commits.iter().flatten() {
        input.extend_from_slice(commit);
        input.push(b'\n');
    }
    let listed = git.git(["rev-list", "--stdin"]).input(input).run()?;
    if !listed.success() {
        return Ok(named);
    }
    let listed: HashSet<&[u8]> = lines(&listed.stdout).collect();
    let mut unsure = Vec::new();
    for (name, commit) in named.into_iter().zip(commits) {
        match commit {
            Some(commit) if listed.contains(commit) => unsure.push((name, commit)),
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
    let walk = [
        vec!["rev-list".into(), format!("--max-count={bound}")],
        refs.to_vec(),
        vec!["--".into()],
    ]
    .concat();
    let history = git.git(&walk).run()?;
    if !history.success() {
        return Ok(unsure.into_iter().map(|(name, _)| name).collect());
    }
    let walked: HashSet<&[u8]> = lines(&history.stdout).collect();
    let whole = !walked.is_empty() && walked.len() < bound;
    let mut alone = Vec::new();
    for (name, commit) in unsure {
        if walked.contains(commit) {
            answers.insert(name, Some(true));
        } else if whole {
            answers.insert(name, Some(false));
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

pub fn object_format(settings: &Settings) -> Result<Option<String>, Error> {
    let probe = settings.fact(Fact::ObjectFormat)?;
    let found = if probe.success() {
        probe.stdout_text()
    } else {
        String::new()
    };
    Ok(matches!(found.as_str(), "sha1" | "sha256").then_some(found))
}

pub fn recent_commits(settings: &Settings, commit: &str, limit: usize) -> Vec<String> {
    if limit == 0 || !is_object_name(commit.as_bytes()) {
        return Vec::new();
    }
    let mut vars = settings.git.vars().clone();
    vars.insert("GIT_NO_LAZY_FETCH".into(), "1".into());
    let Ok(git) = settings.git.with_vars(vars) else {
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
            commit,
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
