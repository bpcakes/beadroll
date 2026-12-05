use std::collections::HashSet;

use beadroll_git::{Env, is_object_name};

use crate::error::Error;
use crate::place::{WALKED_PER_COMMIT, default_refs, lines};
use crate::settings::Settings;

const UNKNOWN_PASSED_OVER: &str = "--ignore-missing";

const NOTHING_FETCHED: &str = "--missing=allow-any";

#[derive(Clone, Debug)]
pub struct DefaultBranch {
    name: String,
    refs: Vec<String>,
    git: Env,
}

impl DefaultBranch {
    pub fn find(settings: &Settings) -> Result<Option<DefaultBranch>, Error> {
        let mut vars = settings.git.vars().clone();
        vars.insert("GIT_NO_LAZY_FETCH".into(), "1".into());
        let git = settings.git.with_vars(vars)?;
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

    pub fn merged(&self, commits: &[&str]) -> Result<Vec<bool>, Error> {
        let mut seen = HashSet::new();
        let asked: Vec<&str> = (commits.iter().copied())
            .filter(|commit| is_object_name(commit.as_bytes()) && seen.insert(*commit))
            .collect();
        let merged: HashSet<&str> = if asked.is_empty() {
            HashSet::new()
        } else {
            self.merged_among(&asked)?.into_iter().collect()
        };
        Ok((commits.iter())
            .map(|commit| merged.contains(commit))
            .collect())
    }

    fn tips(&self) -> Result<Option<Vec<String>>, Error> {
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
            match tip.filter(|tip| is_object_name(tip)) {
                Some(tip) => tips.push(String::from_utf8_lossy(tip).into_owned()),
                None => return Ok(None),
            }
        }
        Ok(Some(tips))
    }

    fn merged_among<'c>(&self, asked: &[&'c str]) -> Result<Vec<&'c str>, Error> {
        let Some(tips) = self.tips()? else {
            return Ok(Vec::new());
        };
        let mut input: Vec<u8> = (tips.iter())
            .flat_map(|tip| format!("^{tip}\n").into_bytes())
            .collect();
        for commit in asked {
            input.extend_from_slice(commit.as_bytes());
            input.push(b'\n');
        }
        let outside = ["rev-list", UNKNOWN_PASSED_OVER, NOTHING_FETCHED, "--stdin"];
        let outside = self.git.git(outside).input(input).run()?;
        if !outside.success() {
            return Ok(Vec::new());
        }
        let outside: HashSet<&[u8]> = lines(&outside.stdout).collect();
        let (listed, inside): (Vec<&str>, Vec<&str>) =
            (asked.iter().copied()).partition(|commit| outside.contains(commit.as_bytes()));
        let known = if inside.is_empty() {
            HashSet::new()
        } else {
            let names: String = inside.iter().map(|name| format!("{name}\n")).collect();
            let known = [
                "rev-list",
                "--no-walk",
                UNKNOWN_PASSED_OVER,
                NOTHING_FETCHED,
                "--stdin",
            ];
            let known = self.git.git(known).input(names).run()?;
            if !known.success() {
                return Ok(Vec::new());
            }
            lines(&known.stdout).map(<[u8]>::to_vec).collect()
        };
        let found = self.in_history(&tips, &listed)?;
        let contained: Vec<&str> = (asked.iter().copied())
            .filter(|commit| known.contains(commit.as_bytes()) || found.contains(commit))
            .collect();
        if contained.is_empty() || !self.whole_history()? {
            return Ok(Vec::new());
        }
        let mut merged = Vec::new();
        for (commit, mainline) in contained.iter().zip(self.on_mainline(&tips, &contained)?) {
            if mainline == Some(false) {
                merged.push(*commit);
            }
        }
        Ok(merged)
    }

    fn in_history<'c>(
        &self,
        tips: &[String],
        listed: &[&'c str],
    ) -> Result<HashSet<&'c str>, Error> {
        if listed.is_empty() {
            return Ok(HashSet::new());
        }
        let bound = WALKED_PER_COMMIT * listed.len();
        let mut walk = vec!["rev-list".to_owned(), format!("--max-count={bound}")];
        walk.extend(tips.iter().cloned());
        walk.push("--".to_owned());
        let history = self.git.git(&walk).run()?;
        if !history.success() {
            return Ok(HashSet::new());
        }
        let walked: HashSet<&[u8]> = lines(&history.stdout).collect();
        Ok((listed.iter().copied())
            .filter(|commit| walked.contains(commit.as_bytes()))
            .collect())
    }

    fn whole_history(&self) -> Result<bool, Error> {
        let shallow = (self.git.git(["rev-parse", "--is-shallow-repository"])).run()?;
        Ok(shallow.success() && lines(&shallow.stdout).eq([b"false".as_slice()]))
    }

    fn on_mainline(&self, tips: &[String], contained: &[&str]) -> Result<Vec<Option<bool>>, Error> {
        let mut answers = vec![Some(false); contained.len()];
        for tip in tips {
            let on = self.on_first_parents(tip, contained)?;
            for (answer, on) in answers.iter_mut().zip(on) {
                *answer = match (*answer, on) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
        }
        Ok(answers)
    }

    fn on_first_parents(&self, tip: &str, contained: &[&str]) -> Result<Vec<Option<bool>>, Error> {
        let bound = WALKED_PER_COMMIT * contained.len();
        let walk = [
            "rev-list",
            "--first-parent",
            &format!("--max-count={bound}"),
            tip,
            "--",
        ];
        let walked = self.git.git(walk).run()?;
        if !walked.success() {
            return Ok(vec![None; contained.len()]);
        }
        let listed: Vec<&[u8]> = lines(&walked.stdout).collect();
        let last = listed.last().copied();
        let listed: HashSet<&[u8]> = listed.into_iter().collect();
        let whole = !listed.is_empty() && listed.len() < bound;
        let mut answers: Vec<Option<bool>> = (contained.iter())
            .map(|commit| {
                if listed.contains(commit.as_bytes()) {
                    Some(true)
                } else if whole {
                    Some(false)
                } else {
                    None
                }
            })
            .collect();
        let open: Vec<&str> = (answers.iter().zip(contained))
            .filter(|(answer, _)| answer.is_none())
            .map(|(_, commit)| *commit)
            .collect();
        let Some(last) = last.filter(|_| !open.is_empty()) else {
            return Ok(answers);
        };
        let mut input = b"^".to_vec();
        input.extend_from_slice(last);
        input.push(b'\n');
        for commit in &open {
            input.extend_from_slice(commit.as_bytes());
            input.push(b'\n');
        }
        let below = ["rev-list", "--ancestry-path", NOTHING_FETCHED, "--stdin"];
        let below = self.git.git(below).input(input).run()?;
        if !below.success() {
            return Ok(answers);
        }
        let below: HashSet<&[u8]> = lines(&below.stdout).collect();
        for (answer, commit) in answers.iter_mut().zip(contained) {
            if answer.is_none() && below.contains(commit.as_bytes()) {
                *answer = Some(false);
            }
        }
        Ok(answers)
    }
}
