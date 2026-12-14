use std::collections::{HashMap, HashSet};

use beadroll_git::Oid;

use super::{DefaultBranch, LandedCommit, NOTHING_FETCHED, short_ref};
use crate::error::Error;
use crate::place::{lines, revision_input};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimQuery<'a> {
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimGitStatus {
    Landed {
        merge_commit: Option<String>,
        ahead: Option<u64>,
    },
    Ahead {
        commits: u64,
        ref_name: Option<String>,
    },
    OnBase {
        ref_name: Option<String>,
    },
    DefaultBranch,
    NotLocal,
    Unknown,
}

impl DefaultBranch {
    pub fn claim_statuses(&self, claims: &[ClaimQuery<'_>]) -> Result<Vec<ClaimGitStatus>, Error> {
        if claims.is_empty() {
            return Ok(Vec::new());
        }
        let needs_git = claims.iter().any(|claim| match claim.branch {
            Some(branch) => branch != self.name,
            None => claim.commit.is_some(),
        });
        if !needs_git {
            return Ok(self.unresolved_statuses(claims));
        }
        let Some(tips) = self.tips()? else {
            return Ok(self.unresolved_statuses(claims));
        };
        if !self.whole_history()? {
            return Ok(self.unresolved_statuses(claims));
        }

        let mut wanted_refs = HashSet::new();
        for claim in claims {
            if let Some(branch) = claim.branch.filter(|b| *b != self.name) {
                wanted_refs.insert(format!("refs/heads/{branch}"));
                wanted_refs.insert(format!("refs/remotes/origin/{branch}"));
            }
        }
        let branch_refs = if wanted_refs.is_empty() {
            HashMap::new()
        } else {
            self.resolve_branch_refs(&wanted_refs)?
        };

        let mut asked = Vec::new();
        let mut seen = HashSet::new();
        let mut push_oid = |oid: Oid| {
            if seen.insert(oid.clone()) {
                asked.push(oid);
            }
        };
        for claim in claims {
            if claim.branch == Some(self.name.as_str()) {
                continue;
            }
            if let Some(oid) = claim.commit.and_then(Oid::parse) {
                push_oid(oid);
            }
            if let Some(branch) = claim.branch {
                for full in [
                    format!("refs/heads/{branch}"),
                    format!("refs/remotes/origin/{branch}"),
                ] {
                    if let Some(oid) = branch_refs.get(&full) {
                        push_oid(oid.clone());
                    }
                }
            }
        }
        let landed = self.landed_among(&tips, &asked)?;

        let detached_oids: Vec<Oid> = claims
            .iter()
            .filter(|claim| claim.branch.is_none())
            .filter_map(|claim| claim.commit.and_then(Oid::parse))
            .filter(|oid| !landed.contains_key(oid))
            .collect();
        let detached_refs: Vec<&Oid> = detached_oids.iter().collect();
        let known_detached = self.known_commits(&detached_refs)?;

        let mut ahead_cache: HashMap<Oid, Option<u64>> = HashMap::new();
        let mut out = Vec::with_capacity(claims.len());
        for claim in claims {
            out.push(self.judge_claim(
                claim,
                &tips,
                &branch_refs,
                &landed,
                &known_detached,
                &mut ahead_cache,
            )?);
        }
        Ok(out)
    }

    fn unresolved_statuses(&self, claims: &[ClaimQuery<'_>]) -> Vec<ClaimGitStatus> {
        claims
            .iter()
            .map(|claim| {
                if claim.branch == Some(self.name.as_str()) {
                    ClaimGitStatus::DefaultBranch
                } else {
                    ClaimGitStatus::Unknown
                }
            })
            .collect()
    }

    fn judge_claim(
        &self,
        claim: &ClaimQuery<'_>,
        tips: &[Oid],
        branch_refs: &HashMap<String, Oid>,
        landed: &HashMap<Oid, LandedCommit>,
        known_detached: &HashSet<Vec<u8>>,
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        if claim.branch == Some(self.name.as_str()) {
            return Ok(ClaimGitStatus::DefaultBranch);
        }
        if let Some(branch) = claim.branch {
            let local_full = format!("refs/heads/{branch}");
            let origin_full = format!("refs/remotes/origin/{branch}");
            let candidates: Vec<(&str, &Oid)> = [local_full.as_str(), origin_full.as_str()]
                .into_iter()
                .filter_map(|full| Some((full, branch_refs.get(full)?)))
                .collect();

            if let Some(entry) = claim
                .commit
                .and_then(Oid::parse)
                .and_then(|oid| landed.get(&oid))
            {
                let ahead = self.max_ahead(tips, &candidates, ahead_cache)?;
                return Ok(ClaimGitStatus::Landed {
                    merge_commit: entry.merge_commit.clone(),
                    ahead: ahead.filter(|count| *count > 0),
                });
            }

            if candidates.is_empty() {
                return Ok(ClaimGitStatus::NotLocal);
            }

            let mut best: Option<(u64, &str, &Oid)> = None;
            for (full, oid) in &candidates {
                let Some(count) = self.ahead_cached(tips, oid, ahead_cache)? else {
                    continue;
                };
                if best.is_none_or(|(best_count, _, _)| count > best_count) {
                    best = Some((count, *full, *oid));
                }
            }
            let Some((count, best_ref, best_oid)) = best else {
                return Ok(ClaimGitStatus::Unknown);
            };
            if count > 0 {
                return Ok(ClaimGitStatus::Ahead {
                    commits: count,
                    ref_name: Some(short_ref(best_ref).to_owned()),
                });
            }
            let landed_ref = candidates
                .iter()
                .find_map(|(_, oid)| landed.get(*oid))
                .or_else(|| landed.get(best_oid));
            if let Some(entry) = landed_ref {
                return Ok(ClaimGitStatus::Landed {
                    merge_commit: entry.merge_commit.clone(),
                    ahead: None,
                });
            }
            return Ok(ClaimGitStatus::OnBase {
                ref_name: Some(short_ref(best_ref).to_owned()),
            });
        }

        let Some(commit) = claim.commit else {
            return Ok(ClaimGitStatus::Unknown);
        };
        let Some(oid) = Oid::parse(commit) else {
            return Ok(ClaimGitStatus::Unknown);
        };
        if let Some(entry) = landed.get(&oid) {
            return Ok(ClaimGitStatus::Landed {
                merge_commit: entry.merge_commit.clone(),
                ahead: None,
            });
        }
        if !known_detached.contains(oid.as_str().as_bytes()) {
            return Ok(ClaimGitStatus::NotLocal);
        }
        match self.ahead_cached(tips, &oid, ahead_cache)? {
            Some(0) => Ok(ClaimGitStatus::OnBase { ref_name: None }),
            Some(commits) => Ok(ClaimGitStatus::Ahead {
                commits,
                ref_name: None,
            }),
            None => Ok(ClaimGitStatus::Unknown),
        }
    }

    fn resolve_branch_refs(&self, wanted: &HashSet<String>) -> Result<HashMap<String, Oid>, Error> {
        let ask = [
            "for-each-ref",
            "--format=%(objecttype) %(objectname) %(refname)",
            "refs/heads",
            "refs/remotes/origin",
        ];
        let out = self.git.git(ask).run()?;
        if !out.success() {
            return Ok(HashMap::new());
        }
        let mut found = HashMap::new();
        for line in lines(&out.stdout) {
            let Ok(text) = std::str::from_utf8(line) else {
                continue;
            };
            let Some((kind, rest)) = text.split_once(' ') else {
                continue;
            };
            if kind != "commit" {
                continue;
            }
            let Some((hex, refname)) = rest.split_once(' ') else {
                continue;
            };
            if wanted.contains(refname)
                && let Some(oid) = Oid::parse(hex)
            {
                found.insert(refname.to_owned(), oid);
            }
        }
        Ok(found)
    }

    fn max_ahead(
        &self,
        tips: &[Oid],
        candidates: &[(&str, &Oid)],
        cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<Option<u64>, Error> {
        let mut highest: Option<u64> = None;
        for (_, oid) in candidates {
            if let Some(count) = self.ahead_cached(tips, oid, cache)? {
                highest = Some(highest.map_or(count, |prev| prev.max(count)));
            }
        }
        Ok(highest)
    }

    fn ahead_cached(
        &self,
        tips: &[Oid],
        oid: &Oid,
        cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<Option<u64>, Error> {
        if let Some(cached) = cache.get(oid) {
            return Ok(*cached);
        }
        let count = self.ahead_count(tips, oid)?;
        cache.insert(oid.clone(), count);
        Ok(count)
    }

    fn ahead_count(&self, tips: &[Oid], oid: &Oid) -> Result<Option<u64>, Error> {
        let input = revision_input(tips.iter().map(|tip| tip.as_str().as_bytes()), [oid]);
        let ask = ["rev-list", "--count", NOTHING_FETCHED, "--stdin"];
        let out = self.git.git(ask).input(input).run()?;
        if !out.success() {
            return Ok(None);
        }
        let text = lines(&out.stdout)
            .next()
            .and_then(|line| std::str::from_utf8(line).ok());
        Ok(text.and_then(|s| s.parse::<u64>().ok()))
    }
}
