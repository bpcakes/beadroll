mod claims;

use std::collections::{HashMap, HashSet};

use beadroll_git::{Env, Oid};

pub use claims::{ClaimGitStatus, ClaimQuery};

use crate::error::Error;
use crate::place::{
    WALKED_PER_COMMIT, bounded_history, default_refs, history_contains, lines, revision_input,
};
use crate::settings::Settings;

const UNKNOWN_PASSED_OVER: &str = "--ignore-missing";

const NOTHING_FETCHED: &str = "--missing=allow-any";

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
        let Some(first) = refs.first() else {
            return Ok(None);
        };
        let name = (first.strip_prefix("refs/remotes/origin/"))
            .or_else(|| first.strip_prefix("refs/heads/"))
            .unwrap_or(first)
            .to_owned();
        Ok(Some(DefaultBranch { name, refs, git }))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn head_info(&self) -> Result<Option<DefaultRefInfo>, Error> {
        let Some(tips) = self.tips()? else {
            return Ok(None);
        };
        let (Some(first_ref), Some(first_tip)) = (self.refs.first(), tips.first()) else {
            return Ok(None);
        };
        Ok(Some(DefaultRefInfo {
            default_branch: self.name.clone(),
            ref_name: short_ref(first_ref).to_owned(),
            commit: first_tip.as_str().to_owned(),
        }))
    }

    pub fn merged(&self, commits: &[&str]) -> Result<Vec<bool>, Error> {
        Ok(self
            .landed(commits)?
            .into_iter()
            .map(|entry| entry.is_some())
            .collect())
    }

    pub fn landed(&self, commits: &[&str]) -> Result<Vec<Option<LandedCommit>>, Error> {
        let mut seen = HashSet::new();
        let asked: Vec<Oid> = (commits.iter().copied())
            .filter(|commit| seen.insert(*commit))
            .filter_map(Oid::parse)
            .collect();
        let found: HashMap<Oid, LandedCommit> = if asked.is_empty() {
            HashMap::new()
        } else if let Some(tips) = self.tips()? {
            self.landed_among(&tips, &asked)?
        } else {
            HashMap::new()
        };
        Ok((commits.iter())
            .map(|commit| Oid::parse(commit).and_then(|oid| found.get(&oid).cloned()))
            .collect())
    }

    pub(super) fn tips(&self) -> Result<Option<Vec<Oid>>, Error> {
        let mut ask = vec![
            "rev-parse".to_owned(),
            "--verify".to_owned(),
            "-q".to_owned(),
        ];
        let mut tips = Vec::new();
        for target in &self.refs {
            ask.truncate(3);
            ask.push(format!("{target}^{{commit}}"));
            let tip = self.git.git(&ask).run()?;
            let tip = lines(&tip.stdout).next().filter(|_| tip.success());
            match tip.and_then(Oid::from_bytes) {
                Some(tip) => tips.push(tip),
                None => return Ok(None),
            }
        }
        Ok(Some(tips))
    }

    pub(super) fn landed_among(
        &self,
        tips: &[Oid],
        asked: &[Oid],
    ) -> Result<HashMap<Oid, LandedCommit>, Error> {
        if asked.is_empty() {
            return Ok(HashMap::new());
        }
        let input = revision_input(tips.iter().map(|tip| tip.as_str().as_bytes()), asked);
        let outside = ["rev-list", UNKNOWN_PASSED_OVER, NOTHING_FETCHED, "--stdin"];
        let outside = self.git.git(outside).input(input).run()?;
        if !outside.success() {
            return Ok(HashMap::new());
        }
        let outside: HashSet<&[u8]> = lines(&outside.stdout).collect();
        let (listed, inside): (Vec<&Oid>, Vec<&Oid>) = asked
            .iter()
            .partition(|commit| outside.contains(commit.as_str().as_bytes()));
        let known = if inside.is_empty() {
            HashSet::new()
        } else {
            self.known_commits(&inside)?
        };
        let found = self.in_history(tips, &listed)?;
        let contained: Vec<&Oid> = asked
            .iter()
            .filter(|commit| known.contains(commit.as_str().as_bytes()) || found.contains(commit))
            .collect();
        if contained.is_empty() || !self.whole_history()? {
            return Ok(HashMap::new());
        }
        let mainline = self.on_mainline(tips, &contained)?;
        let mut landed = HashMap::new();
        for (commit, on_line) in contained.iter().zip(mainline.answers) {
            if on_line == Some(false) {
                let merge_commit = self.find_merge_commit(commit, tips, &mainline.first_parents)?;
                landed.insert((*commit).clone(), LandedCommit { merge_commit });
            }
        }
        Ok(landed)
    }

    pub(super) fn known_commits(&self, asked: &[&Oid]) -> Result<HashSet<Vec<u8>>, Error> {
        if asked.is_empty() {
            return Ok(HashSet::new());
        }
        let names = revision_input([], asked.iter().copied());
        let known = [
            "rev-list",
            "--no-walk",
            UNKNOWN_PASSED_OVER,
            NOTHING_FETCHED,
            "--stdin",
        ];
        let known = self.git.git(known).input(names).run()?;
        if !known.success() {
            return Ok(HashSet::new());
        }
        Ok(lines(&known.stdout).map(<[u8]>::to_vec).collect())
    }

    fn in_history<'c>(&self, tips: &[Oid], listed: &[&'c Oid]) -> Result<HashSet<&'c Oid>, Error> {
        if listed.is_empty() {
            return Ok(HashSet::new());
        }
        let bound = WALKED_PER_COMMIT * listed.len();
        let history = bounded_history(&self.git, tips, bound)?;
        if !history.success() {
            return Ok(HashSet::new());
        }
        let walked: HashSet<&[u8]> = lines(&history.stdout).collect();
        Ok((listed.iter().copied())
            .filter(|commit| walked.contains(commit.as_str().as_bytes()))
            .collect())
    }

    pub(super) fn whole_history(&self) -> Result<bool, Error> {
        let shallow = (self.git.git(["rev-parse", "--is-shallow-repository"])).run()?;
        Ok(shallow.success() && lines(&shallow.stdout).eq([b"false".as_slice()]))
    }

    fn on_mainline(&self, tips: &[Oid], contained: &[&Oid]) -> Result<Mainline, Error> {
        let mut answers = vec![Some(false); contained.len()];
        let mut first_parents = Vec::with_capacity(tips.len());
        for tip in tips {
            let walked = self.on_first_parents(tip, contained)?;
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

    fn on_first_parents(&self, tip: &Oid, contained: &[&Oid]) -> Result<FirstParents, Error> {
        let bound = WALKED_PER_COMMIT * contained.len();
        let walk = [
            "rev-list",
            "--first-parent",
            &format!("--max-count={bound}"),
            NOTHING_FETCHED,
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
        let listed_vec: Vec<&[u8]> = lines(&walked.stdout).collect();
        let last = listed_vec.last().copied();
        let positions: HashMap<Vec<u8>, usize> = listed_vec
            .iter()
            .enumerate()
            .map(|(index, line)| (line.to_vec(), index))
            .collect();
        let listed: HashSet<&[u8]> = listed_vec.into_iter().collect();
        let mut answers: Vec<_> = contained
            .iter()
            .map(|commit| history_contains(&listed, bound, commit))
            .collect();
        let open: Vec<&Oid> = (answers.iter().zip(contained))
            .filter(|(answer, _)| answer.is_none())
            .map(|(_, commit)| *commit)
            .collect();
        let Some(last) = last.filter(|_| !open.is_empty()) else {
            return Ok(FirstParents { answers, positions });
        };
        let input = revision_input([last], open);
        let below = ["rev-list", "--ancestry-path", NOTHING_FETCHED, "--stdin"];
        let below = self.git.git(below).input(input).run()?;
        if !below.success() {
            return Ok(FirstParents { answers, positions });
        }
        let below: HashSet<&[u8]> = lines(&below.stdout).collect();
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
                NOTHING_FETCHED,
                "--stdin",
            ];
            let out = self.git.git(ask).input(input).run()?;
            if !out.success() {
                continue;
            }
            let oldest = lines(&out.stdout)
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
