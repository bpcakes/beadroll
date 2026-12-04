//! Whether work recorded on a branch has since reached the default branch through a merge: what
//! tells a commit made on another branch from one the default branch was itself at.
//!
//! An event records the branch and the commit it was made on, and a branch just created records
//! the default branch's own commit. That commit is contained in the default branch, as a merged
//! one is, but it is on the default branch's first-parent history, where a commit a merge brought
//! in is not. So only a commit that a default ref contains and that no default ref has on its
//! first-parent history counts as merged here. A fast-forward leaves the branch's commits on that
//! history, where they cannot be told from the default branch's own; a rebase or a squash makes
//! new commits, and the recorded one is in no default ref at all.
//!
//! Everything is asked of the local repository, in a number of gits that does not grow with the
//! commits asked about. A partial clone is not made to ask its remote for a commit it has never
//! seen: the names an event recorded go only to `rev-list --missing=allow-any`, which fetches
//! nothing, and `GIT_NO_LAZY_FETCH` is set for the gits that know it. A shallow clone is asked
//! nothing, as its first-parent history ends where the clone does, and a commit past that end
//! could look merged. An answer git leaves open is never "merged".

use std::collections::HashSet;

use beadroll_git::{Env, is_object_name};

use crate::error::Error;
use crate::place::{WALKED_PER_COMMIT, default_refs, lines};
use crate::settings::Settings;

/// Makes `rev-list` pass over a name no object here has, instead of failing.
const UNKNOWN_PASSED_OVER: &str = "--ignore-missing";

/// Makes `rev-list` take a missing object as missing: in a partial clone it would otherwise ask
/// the remote for it, with any git.
const NOTHING_FETCHED: &str = "--missing=allow-any";

/// The default branch as the repository bead runs in knows it: its name, and the refs that stand
/// for it (`refs/remotes/origin/NAME` and `refs/heads/NAME`, those that exist), found once for
/// every question asked of it.
#[derive(Clone, Debug)]
pub struct DefaultBranch {
    name: String,
    refs: Vec<String>,
    git: Env,
}

impl DefaultBranch {
    /// The default branch here, as [`crate::merged_into_default`] finds it: origin/HEAD's branch,
    /// else `main`, else `master`; `None` when no such ref exists, as outside a repository.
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

    /// Its name, as an event made on it records its branch: `main`, or `release/main`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether each of `commits`, in their order, was made on another branch and has come into
    /// this one through a merge commit: a default ref contains it, and none has it on its
    /// first-parent history. False for everything else, and for whatever git leaves open: a name
    /// that is not a full object name, a commit unknown here, another kind of object, a history
    /// too long to settle. Every question is asked of the commits the default refs were at when
    /// it began ([`Self::tips`]), so a fetch or a reset made meanwhile cannot mix two states.
    ///
    /// One `rev-list` answers which of them a default ref contains: it lists what the tips do not
    /// reach, walking from the commits and from the tips, and git leaves out only what it found
    /// the tips reach, so a commit it does not list is contained whatever the commits' dates say;
    /// an object missing from the repository only makes it list more. Names git does not know are
    /// passed over there, so a second `rev-list`, which walks nothing, tells the known commits
    /// among those not listed. One it lists may still be contained, where commit dates disagree
    /// with history, and those are looked for in the tips' history itself
    /// ([`Self::in_history`]). Whether the contained ones are on the first-parent history is
    /// asked last ([`Self::on_mainline`]), and not at all in a shallow clone. The gits started
    /// grow with the default refs, at most two, and never with the commits asked about.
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

    /// The commits the default refs are at now, one for each ref, in their order; `None` when git
    /// cannot say for one of them.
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

    /// Those of `asked`, distinct full object names, that are merged, in that order.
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
            // a name git does not know was passed over: what is listed under its own name is a
            // commit here, where a tag is listed under its commit's and other objects not at all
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

    /// Those of `listed`, commits the first `rev-list` of [`Self::merged_among`] listed, that the
    /// history of `tips` holds all the same: `rev-list` stops walking the tips' history by commit
    /// date, a few commits after all it has left to walk is what the tips reach, and where dates
    /// disagree with history (a commit made while the clock was ahead) it can list a commit a
    /// tip contains. So the tips' history itself is listed, newest first, up to
    /// [`WALKED_PER_COMMIT`] commits for each of them, as [`crate::merged_into_default`] does: one
    /// it lists is contained, and one it does not is left not merged.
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
        // a file named like a commit would make git ask which of them is meant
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

    /// Whether the repository has its commits' whole history, as a shallow clone has not. There a
    /// commit past the end of the first-parent history the clone kept, and kept itself because a
    /// merged branch started from it, would look like one a merge brought in.
    fn whole_history(&self) -> Result<bool, Error> {
        let shallow = (self.git.git(["rev-parse", "--is-shallow-repository"])).run()?;
        Ok(shallow.success() && lines(&shallow.stdout).eq([b"false".as_slice()]))
    }

    /// Whether each of `contained`, commits a tip contains, is on a tip's first-parent history;
    /// `None` where the walks below end before they can say. Each tip is asked alone, in at most
    /// two gits however many commits are asked about ([`Self::on_first_parents`]): on one tip's
    /// history is on the default branch's, and off it means off every tip's.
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

    /// Whether each of `contained` is on `tip`'s first-parent history; `None` where the walks end
    /// before they can say.
    ///
    /// One `rev-list --first-parent` lists that history from `tip`, up to [`WALKED_PER_COMMIT`]
    /// commits for each commit asked about: one it lists is on it, and when it ends before that
    /// bound, one it does not list is not. When it reaches the bound, a commit it did not list is
    /// off that history once the walk has gone below it: when the last commit it listed is an
    /// ancestor of it, for a commit further down that history is an ancestor of the last one, and
    /// no commit is its own ancestor's ancestor. One `rev-list --ancestry-path` from that last
    /// commit answers this for them all, listing those it is an ancestor of; it follows parents,
    /// never dates. The others are left open: a branch that started further down than the walk
    /// went, or a commit of that history the walk did not reach.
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
        // a tip is a commit, which lists itself, so nothing listed is no history, not all of it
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
