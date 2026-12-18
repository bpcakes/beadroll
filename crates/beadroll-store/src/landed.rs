mod claims;
mod messages;
pub(crate) mod plumbing;

use std::collections::{HashMap, HashSet};

use beadroll_git::{Env, Oid};

pub use claims::{ClaimGitStatus, ClaimQuery, ClaimStatusReport, PostMergeAhead, RefLocation};
pub use messages::{CommitMessage, FirstParentHistory, HistoryBound, HistoryCompleteness};

use crate::error::Error;
use crate::place::{
    bounded_history, default_refs, default_refs_checked, lines, revision_input, with_c_locale,
};
use crate::settings::Settings;
use plumbing::{
    NO_FETCH_PRINT, ProbePolicy, TipResolution, UNKNOWN_PASSED_OVER, WalkCompleteness,
    known_local_commits, parse_walk, resolve_ref_commits, resolve_ref_tips,
};

pub const FIRST_PARENT_WINDOW: usize = 2_000;

const HISTORY_WINDOW: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LandedDetail {
    MembershipOnly,
    WithMergeCommit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultRefInfo {
    pub default_branch: String,
    pub ref_name: String,
    pub commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedCommit {
    pub merge_commit: Option<String>,
}

pub(super) struct BaseSnapshot {
    pub(super) tips: Vec<Oid>,
    pub(super) bases: Vec<DefaultRefInfo>,
}

struct FirstParents {
    answers: Vec<Option<bool>>,
    positions: HashMap<Vec<u8>, usize>,
}

struct Mainline {
    answers: Vec<Option<bool>>,
    first_parents: Vec<HashMap<Vec<u8>, usize>>,
}

#[derive(Clone, Debug)]
pub struct DefaultBranch {
    name: String,
    refs: Vec<String>,
    git: Env,
}

impl DefaultBranch {
    pub fn find(settings: &Settings) -> Result<Option<DefaultBranch>, Error> {
        let git = settings.git_without_lazy_fetch()?;
        let refs = default_refs(&git)?;
        Ok(from_refs(git, refs))
    }

    pub fn find_checked(settings: &Settings) -> Result<Option<DefaultBranch>, Error> {
        let git = with_c_locale(&settings.git_without_lazy_fetch()?)?;
        let refs = default_refs_checked(&git)?;
        Ok(from_refs(git, refs))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn head_info(&self) -> Result<Option<DefaultRefInfo>, Error> {
        Ok(self
            .snapshot()?
            .and_then(|snapshot| snapshot.bases.into_iter().next()))
    }

    pub fn merged(&self, commits: &[&str]) -> Result<Vec<bool>, Error> {
        Ok(self
            .resolve_landed(commits, LandedDetail::MembershipOnly)?
            .into_iter()
            .map(|entry| entry.is_some())
            .collect())
    }

    pub fn landed(&self, commits: &[&str]) -> Result<Vec<Option<LandedCommit>>, Error> {
        self.resolve_landed(commits, LandedDetail::WithMergeCommit)
    }

    fn resolve_landed(
        &self,
        commits: &[&str],
        detail: LandedDetail,
    ) -> Result<Vec<Option<LandedCommit>>, Error> {
        let mut seen = HashSet::new();
        let asked: Vec<Oid> = (commits.iter().copied())
            .filter(|commit| seen.insert(*commit))
            .filter_map(Oid::parse)
            .collect();
        let found: HashMap<Oid, LandedCommit> = if asked.is_empty() {
            HashMap::new()
        } else if let Some(snapshot) = self.snapshot()? {
            self.landed_among(&snapshot.tips, &asked, detail)?
        } else {
            HashMap::new()
        };
        Ok((commits.iter())
            .map(|commit| Oid::parse(commit).and_then(|oid| found.get(&oid).cloned()))
            .collect())
    }

    pub(super) fn snapshot(&self) -> Result<Option<BaseSnapshot>, Error> {
        let Some(resolved) = resolve_ref_commits(&self.git, &self.refs)? else {
            return Ok(None);
        };
        let mut tips = Vec::with_capacity(resolved.len());
        let mut bases = Vec::with_capacity(resolved.len());
        let mut seen = HashSet::with_capacity(resolved.len());
        for (full_ref, oid) in resolved {
            if seen.insert(oid.clone()) {
                bases.push(DefaultRefInfo {
                    default_branch: self.name.clone(),
                    ref_name: short_ref(&full_ref).to_owned(),
                    commit: oid.as_str().to_owned(),
                });
                tips.push(oid);
            }
        }
        Ok((!tips.is_empty()).then_some(BaseSnapshot { tips, bases }))
    }

    fn available_tips(&self, git: &Env) -> Result<Option<(Vec<Oid>, WalkCompleteness)>, Error> {
        let Some(resolved) = resolve_ref_tips(
            git,
            &self.refs,
            TipResolution::AvailableOnly,
            ProbePolicy::PropagateErrors,
        )?
        else {
            return Ok(None);
        };
        let mut tips = Vec::with_capacity(resolved.refs.len());
        let mut seen = HashSet::with_capacity(resolved.refs.len());
        for (_, oid) in resolved.refs {
            if seen.insert(oid.clone()) {
                tips.push(oid);
            }
        }
        Ok((!tips.is_empty()).then_some((tips, resolved.completeness)))
    }

    pub(super) fn landed_among(
        &self,
        tips: &[Oid],
        asked: &[Oid],
        detail: LandedDetail,
    ) -> Result<HashMap<Oid, LandedCommit>, Error> {
        if asked.is_empty() {
            return Ok(HashMap::new());
        }
        let input = revision_input(tips.iter().map(|tip| tip.as_str().as_bytes()), asked);
        let outside = ["rev-list", UNKNOWN_PASSED_OVER, NO_FETCH_PRINT, "--stdin"];
        let outside = self.git.git(outside).input(input).run()?;
        if !outside.success() {
            return Ok(HashMap::new());
        }
        let outside: HashSet<&[u8]> = parse_walk(&outside.stdout).lines.into_iter().collect();
        let (listed, inside): (Vec<&Oid>, Vec<&Oid>) = asked
            .iter()
            .partition(|commit| outside.contains(commit.as_str().as_bytes()));
        let known = if inside.is_empty() {
            HashSet::new()
        } else {
            known_local_commits(&self.git, &inside)?.unwrap_or_default()
        };
        let found = self.in_history(tips, &listed)?;
        let contained: Vec<&Oid> = asked
            .iter()
            .filter(|commit| known.contains(commit.as_str().as_bytes()) || found.contains(commit))
            .collect();
        if contained.is_empty() || !self.whole_history()? {
            return Ok(HashMap::new());
        }
        let mainline = self.on_mainline(tips, &contained, detail)?;
        let mut landed = HashMap::new();
        for (commit, on_line) in contained.iter().zip(mainline.answers) {
            if on_line == Some(false) {
                let merge_commit = match detail {
                    LandedDetail::MembershipOnly => None,
                    LandedDetail::WithMergeCommit => {
                        self.find_merge_commit(commit, tips, &mainline.first_parents)?
                    }
                };
                landed.insert((*commit).clone(), LandedCommit { merge_commit });
            }
        }
        Ok(landed)
    }

    fn in_history<'c>(&self, tips: &[Oid], listed: &[&'c Oid]) -> Result<HashSet<&'c Oid>, Error> {
        if listed.is_empty() {
            return Ok(HashSet::new());
        }
        let history = bounded_history(&self.git, tips, HISTORY_WINDOW)?;
        if !history.success() {
            return Ok(HashSet::new());
        }
        let walked: HashSet<&[u8]> = parse_walk(&history.stdout).lines.into_iter().collect();
        Ok((listed.iter().copied())
            .filter(|commit| walked.contains(commit.as_str().as_bytes()))
            .collect())
    }

    pub(super) fn whole_history(&self) -> Result<bool, Error> {
        let shallow = (self.git.git(["rev-parse", "--is-shallow-repository"])).run()?;
        Ok(shallow.success() && lines(&shallow.stdout).eq([b"false".as_slice()]))
    }

    fn on_mainline(
        &self,
        tips: &[Oid],
        contained: &[&Oid],
        detail: LandedDetail,
    ) -> Result<Mainline, Error> {
        let mut answers = vec![Some(false); contained.len()];
        let mut first_parents = Vec::with_capacity(tips.len());
        for tip in tips {
            let walked = self.on_first_parents(tip, contained, detail)?;
            first_parents.push(walked.positions);
            for (answer, on) in answers.iter_mut().zip(walked.answers) {
                *answer = match (*answer, on) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
        }
        Ok(Mainline {
            answers,
            first_parents,
        })
    }

    fn on_first_parents(
        &self,
        tip: &Oid,
        contained: &[&Oid],
        detail: LandedDetail,
    ) -> Result<FirstParents, Error> {
        let walk = [
            "rev-list",
            "--first-parent",
            &format!("--max-count={FIRST_PARENT_WINDOW}"),
            NO_FETCH_PRINT,
            tip.as_str(),
            "--",
        ];
        let walked = self.git.git(walk).run()?;
        if !walked.success() {
            return Ok(FirstParents {
                answers: vec![None; contained.len()],
                positions: HashMap::new(),
            });
        }
        let parsed = parse_walk(&walked.stdout);
        let listed_vec = parsed.lines;
        let last = listed_vec.last().copied();
        let reached_root = parsed.completeness == WalkCompleteness::Complete
            && !listed_vec.is_empty()
            && listed_vec.len() < FIRST_PARENT_WINDOW;
        let positions: HashMap<Vec<u8>, usize> = match detail {
            LandedDetail::MembershipOnly => HashMap::new(),
            LandedDetail::WithMergeCommit => listed_vec
                .iter()
                .enumerate()
                .map(|(index, line)| (line.to_vec(), index))
                .collect(),
        };
        let listed: HashSet<&[u8]> = listed_vec.into_iter().collect();
        let mut answers: Vec<_> = contained
            .iter()
            .map(|commit| {
                if listed.contains(commit.as_str().as_bytes()) {
                    Some(true)
                } else if reached_root {
                    Some(false)
                } else {
                    None
                }
            })
            .collect();
        let open: Vec<&Oid> = (answers.iter().zip(contained))
            .filter(|(answer, _)| answer.is_none())
            .map(|(_, commit)| *commit)
            .collect();
        let Some(last) = last.filter(|_| !open.is_empty()) else {
            return Ok(FirstParents { answers, positions });
        };
        let input = revision_input([last], open);
        let below = ["rev-list", "--ancestry-path", NO_FETCH_PRINT, "--stdin"];
        let below = self.git.git(below).input(input).run()?;
        if !below.success() {
            return Ok(FirstParents { answers, positions });
        }
        let below: HashSet<&[u8]> = parse_walk(&below.stdout).lines.into_iter().collect();
        for (answer, commit) in answers.iter_mut().zip(contained) {
            if answer.is_none() && below.contains(commit.as_str().as_bytes()) {
                *answer = Some(false);
            }
        }
        Ok(FirstParents { answers, positions })
    }

    fn find_merge_commit(
        &self,
        commit: &Oid,
        tips: &[Oid],
        first_parents: &[HashMap<Vec<u8>, usize>],
    ) -> Result<Option<String>, Error> {
        for (tip, positions) in tips.iter().zip(first_parents) {
            if positions.is_empty() {
                continue;
            }
            let input = revision_input([commit.as_str().as_bytes()], [tip]);
            let ask = [
                "rev-list",
                "--ancestry-path",
                "--merges",
                NO_FETCH_PRINT,
                "--stdin",
            ];
            let out = self.git.git(ask).input(input).run()?;
            if !out.success() {
                continue;
            }
            let parsed = parse_walk(&out.stdout);
            if parsed.completeness != WalkCompleteness::Complete {
                continue;
            }
            let oldest = parsed
                .lines
                .into_iter()
                .filter_map(|line| Some((line, *positions.get(line)?)))
                .max_by_key(|(_, index)| *index);
            if let Some((merge, _)) = oldest
                && let Some(oid) = Oid::from_bytes(merge)
            {
                return Ok(Some(oid.as_str().to_owned()));
            }
        }
        Ok(None)
    }
}

pub(super) fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/remotes/")
        .or_else(|| full.strip_prefix("refs/heads/"))
        .unwrap_or(full)
}

fn from_refs(git: Env, refs: Vec<String>) -> Option<DefaultBranch> {
    let first = refs.first()?;
    let name = (first.strip_prefix("refs/remotes/origin/"))
        .or_else(|| first.strip_prefix("refs/heads/"))
        .unwrap_or(first)
        .to_owned();
    Some(DefaultBranch { name, refs, git })
}
