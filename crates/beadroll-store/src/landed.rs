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

use std::collections::{BTreeSet, HashSet};

use beadroll_git::{Env, is_object_name};

use crate::error::Error;
use crate::place::{WALKED_PER_COMMIT, default_refs, lines};
use crate::settings::Settings;

/// How many commits [`DefaultBranch::merged`] asks about one at a time, when the default branch's
/// first-parent history is too long for one walk to settle them together.
const ASKED_ALONE: usize = 5;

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
    /// too long to settle.
    ///
    /// One `rev-list` answers which of them a default ref contains: it lists what the refs do not
    /// reach, walking from the commits and from the refs, and git leaves out only what it found
    /// the refs reach, so a commit it does not list is contained whatever the commits' dates say
    /// (one it lists may be contained too, and is then not merged here; an object missing from
    /// the repository only makes it list more). Names git does not know are passed over there,
    /// so a second `rev-list`, which walks nothing, tells the known commits among those not
    /// listed. Whether these are on the first-parent history is asked last
    /// ([`Self::on_mainline`]), and not at all in a shallow clone. In a repository where nothing
    /// asked about is contained, that is one git after the default branch is found.
    pub fn merged(&self, commits: &[&str]) -> Result<Vec<bool>, Error> {
        let asked: Vec<&str> = (commits.iter().copied())
            .filter(|commit| is_object_name(commit.as_bytes()))
            .collect::<BTreeSet<&str>>()
            .into_iter()
            .collect();
        let merged = if asked.is_empty() {
            Vec::new()
        } else {
            self.merged_among(&asked)?
        };
        Ok((commits.iter())
            .map(|commit| merged.binary_search(commit).is_ok())
            .collect())
    }

    /// Those of `asked`, distinct full object names in order, that are merged, in that order.
    fn merged_among<'c>(&self, asked: &[&'c str]) -> Result<Vec<&'c str>, Error> {
        let mut input: Vec<u8> = (self.refs.iter())
            .flat_map(|target| format!("^{target}\n").into_bytes())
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
        let inside: Vec<&str> = (asked.iter().copied())
            .filter(|commit| !outside.contains(commit.as_bytes()))
            .collect();
        if inside.is_empty() {
            return Ok(Vec::new());
        }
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
        let known: HashSet<&[u8]> = lines(&known.stdout).collect();
        let contained: Vec<&str> = (inside.into_iter())
            .filter(|commit| known.contains(commit.as_bytes()))
            .collect();
        if contained.is_empty() || !self.whole_history()? {
            return Ok(Vec::new());
        }
        let mut merged = Vec::new();
        for (commit, mainline) in contained.iter().zip(self.on_mainline(&contained)?) {
            if mainline == Some(false) {
                merged.push(*commit);
            }
        }
        Ok(merged)
    }

    /// Whether the repository has its commits' whole history, as a shallow clone has not. There a
    /// commit past the end of the first-parent history the clone kept, and kept itself because a
    /// merged branch started from it, would look like one a merge brought in.
    fn whole_history(&self) -> Result<bool, Error> {
        let shallow = (self.git.git(["rev-parse", "--is-shallow-repository"])).run()?;
        Ok(shallow.success() && lines(&shallow.stdout).eq([b"false".as_slice()]))
    }

    /// Whether each of `contained`, commits a default ref contains, is on a default ref's
    /// first-parent history; `None` where the walks below end before they can say.
    ///
    /// Several commits are looked for in one `rev-list --first-parent` over the default refs, up
    /// to [`WALKED_PER_COMMIT`] commits for each of them: it follows first parents alone and
    /// leaves nothing out, so a commit it lists is on that history, and one it does not list is
    /// not when the walk reached the history's end. A single commit, and the first
    /// [`ASKED_ALONE`] that a longer history leaves unsettled, are each asked alone
    /// ([`Self::alone_on_mainline`]).
    fn on_mainline(&self, contained: &[&str]) -> Result<Vec<Option<bool>>, Error> {
        let mut answers = vec![None; contained.len()];
        if contained.len() > 1 {
            let bound = WALKED_PER_COMMIT * contained.len();
            let Some(walked) = self.first_parents(bound, None)? else {
                return Ok(answers);
            };
            let listed: HashSet<&[u8]> = lines(&walked).collect();
            // a ref that is a commit lists itself, so nothing listed is no history, not all of it
            let whole = !listed.is_empty() && listed.len() < bound;
            for (answer, commit) in answers.iter_mut().zip(contained) {
                if listed.contains(commit.as_bytes()) {
                    *answer = Some(true);
                } else if whole {
                    *answer = Some(false);
                }
            }
        }
        let open = (answers.iter_mut().zip(contained)).filter(|(answer, _)| answer.is_none());
        for (answer, commit) in open.take(ASKED_ALONE) {
            *answer = self.alone_on_mainline(commit)?;
        }
        Ok(answers)
    }

    /// Whether `commit` is on a default ref's first-parent history, asked alone: the walk leaves
    /// out what the commit's parents reach, so it lists the commit itself, at its end, when it
    /// gets there by first parents, and stops a little past the merge that brought it in when it
    /// does not. It can list more than it should where commit dates disagree with history, never
    /// less, and never a commit no first parent leads to, so both answers hold whatever the dates
    /// say. `None` when it lists [`WALKED_PER_COMMIT`] commits without the commit among them.
    fn alone_on_mainline(&self, commit: &str) -> Result<Option<bool>, Error> {
        let Some(walked) = self.first_parents(WALKED_PER_COMMIT, Some(commit))? else {
            return Ok(None);
        };
        let listed = lines(&walked).count();
        Ok(if lines(&walked).any(|line| line == commit.as_bytes()) {
            Some(true)
        } else if listed < WALKED_PER_COMMIT {
            Some(false)
        } else {
            None
        })
    }

    /// What `rev-list --first-parent` lists of the default refs' history, at most `bound`
    /// commits, without what the parents of `below` reach when one is given; `None` when git
    /// failed.
    fn first_parents(&self, bound: usize, below: Option<&str>) -> Result<Option<Vec<u8>>, Error> {
        let mut walk = vec![
            "rev-list".to_owned(),
            "--first-parent".to_owned(),
            format!("--max-count={bound}"),
        ];
        walk.extend(self.refs.iter().cloned());
        if let Some(below) = below {
            walk.extend(["--not".to_owned(), format!("{below}^@")]);
        }
        // a file named like a ref would make git ask which of them is meant
        walk.push("--".to_owned());
        let history = self.git.git(&walk).run()?;
        Ok(history.success().then_some(history.stdout))
    }
}
