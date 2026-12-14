use std::collections::{HashMap, HashSet};

use beadroll_git::Oid;

use super::plumbing::{RefScan, count_ahead, is_ancestor_of, known_local_commits, scan_refs};
use super::{DefaultBranch, DefaultRefInfo, LandedCommit, LandedDetail, short_ref};
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimQuery<'a> {
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefLocation {
    Local,
    RemoteTracking,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostMergeAhead {
    pub commits: u64,
    pub ref_name: String,
    pub location: RefLocation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimGitStatus {
    Landed {
        merge_commit: Option<String>,
        ahead: Option<PostMergeAhead>,
        observed_ref: Option<String>,
        observed_commit: Option<String>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimStatusReport {
    pub bases: Vec<DefaultRefInfo>,
    pub statuses: Vec<ClaimGitStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefAvailability {
    Available,
    Unavailable,
}

struct ScannedRefs {
    availability: RefAvailability,
    valid: HashMap<String, Oid>,
    broken: HashSet<String>,
}

struct JudgeContext<'a> {
    tips: &'a [Oid],
    refs: &'a ScannedRefs,
    landed: &'a HashMap<Oid, LandedCommit>,
    known_recorded: Option<&'a HashSet<Vec<u8>>>,
}

impl DefaultBranch {
    pub fn claim_statuses(&self, claims: &[ClaimQuery<'_>]) -> Result<Vec<ClaimGitStatus>, Error> {
        Ok(self.claim_status_report(claims)?.statuses)
    }

    pub fn claim_status_report(
        &self,
        claims: &[ClaimQuery<'_>],
    ) -> Result<ClaimStatusReport, Error> {
        if claims.is_empty() {
            return Ok(ClaimStatusReport {
                bases: Vec::new(),
                statuses: Vec::new(),
            });
        }
        let needs_git = claims.iter().any(|claim| match claim.branch {
            Some(branch) => branch != self.name,
            None => claim.commit.is_some(),
        });
        if !needs_git {
            return Ok(ClaimStatusReport {
                bases: Vec::new(),
                statuses: self.unresolved_statuses(claims),
            });
        }
        let Some(snapshot) = self.snapshot()? else {
            return Ok(ClaimStatusReport {
                bases: Vec::new(),
                statuses: self.unresolved_statuses(claims),
            });
        };
        if !self.whole_history()? {
            return Ok(ClaimStatusReport {
                bases: snapshot.bases,
                statuses: self.unresolved_statuses(claims),
            });
        }

        let refs = self.scan_branch_refs(claims)?;
        let asked = self.collect_asked_oids(claims, &refs.valid);
        let landed = self.landed_among(&snapshot.tips, &asked, LandedDetail::WithMergeCommit)?;

        let recorded_oids: Vec<Oid> = claims
            .iter()
            .filter(|claim| claim.branch != Some(self.name.as_str()))
            .filter_map(|claim| claim.commit.and_then(Oid::parse))
            .filter(|oid| !landed.contains_key(oid))
            .collect();
        let recorded_refs: Vec<&Oid> = recorded_oids.iter().collect();
        let known_recorded = known_local_commits(&self.git, &recorded_refs)?;

        let ctx = JudgeContext {
            tips: &snapshot.tips,
            refs: &refs,
            landed: &landed,
            known_recorded: known_recorded.as_ref(),
        };
        let mut ahead_cache: HashMap<Oid, Option<u64>> = HashMap::new();
        let mut statuses = Vec::with_capacity(claims.len());
        for claim in claims {
            statuses.push(self.judge_claim(claim, &ctx, &mut ahead_cache)?);
        }
        Ok(ClaimStatusReport {
            bases: snapshot.bases,
            statuses,
        })
    }

    fn scan_branch_refs(&self, claims: &[ClaimQuery<'_>]) -> Result<ScannedRefs, Error> {
        let mut wanted = HashSet::new();
        for claim in claims {
            if let Some(branch) = claim.branch.filter(|b| *b != self.name) {
                wanted.insert(format!("refs/heads/{branch}"));
                wanted.insert(format!("refs/remotes/origin/{branch}"));
            }
        }
        if wanted.is_empty() {
            return Ok(ScannedRefs {
                availability: RefAvailability::Available,
                valid: HashMap::new(),
                broken: HashSet::new(),
            });
        }
        let RefScan::Found(raw) =
            scan_refs(&self.git, &["refs/heads", "refs/remotes/origin"], &wanted)?
        else {
            return Ok(ScannedRefs {
                availability: RefAvailability::Unavailable,
                valid: HashMap::new(),
                broken: HashSet::new(),
            });
        };
        if raw.is_empty() {
            return Ok(ScannedRefs {
                availability: RefAvailability::Available,
                valid: HashMap::new(),
                broken: HashSet::new(),
            });
        }
        let oids: Vec<&Oid> = raw.values().collect();
        let Some(known) = known_local_commits(&self.git, &oids)? else {
            return Ok(ScannedRefs {
                availability: RefAvailability::Unavailable,
                valid: HashMap::new(),
                broken: HashSet::new(),
            });
        };
        let mut valid = HashMap::new();
        let mut broken = HashSet::new();
        for (name, oid) in raw {
            if known.contains(oid.as_str().as_bytes()) {
                valid.insert(name, oid);
            } else {
                broken.insert(name);
            }
        }
        Ok(ScannedRefs {
            availability: RefAvailability::Available,
            valid,
            broken,
        })
    }

    fn collect_asked_oids(
        &self,
        claims: &[ClaimQuery<'_>],
        branch_refs: &HashMap<String, Oid>,
    ) -> Vec<Oid> {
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
        asked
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
        ctx: &JudgeContext<'_>,
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        if claim.branch == Some(self.name.as_str()) {
            return Ok(ClaimGitStatus::DefaultBranch);
        }
        if let Some(branch) = claim.branch {
            return self.judge_branched(branch, claim.commit, ctx, ahead_cache);
        }
        self.judge_detached(claim.commit, ctx, ahead_cache)
    }

    fn judge_branched(
        &self,
        branch: &str,
        commit: Option<&str>,
        ctx: &JudgeContext<'_>,
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        let local_full = format!("refs/heads/{branch}");
        let origin_full = format!("refs/remotes/origin/{branch}");
        let candidates: Vec<(&str, &Oid, RefLocation)> = [
            (local_full.as_str(), RefLocation::Local),
            (origin_full.as_str(), RefLocation::RemoteTracking),
        ]
        .into_iter()
        .filter_map(|(full, loc)| Some((full, ctx.refs.valid.get(full)?, loc)))
        .collect();

        let recorded_oid = commit.and_then(Oid::parse);
        if let Some(entry) = recorded_oid.as_ref().and_then(|oid| ctx.landed.get(oid)) {
            let ahead = self.best_post_merge_ahead(ctx.tips, &candidates, ahead_cache)?;
            return Ok(ClaimGitStatus::Landed {
                merge_commit: entry.merge_commit.clone(),
                ahead,
                observed_ref: None,
                observed_commit: None,
            });
        }

        let has_broken_ref =
            ctx.refs.broken.contains(&local_full) || ctx.refs.broken.contains(&origin_full);
        if ctx.refs.availability == RefAvailability::Unavailable || has_broken_ref {
            return Ok(ClaimGitStatus::Unknown);
        }
        if candidates.is_empty() {
            return Ok(ClaimGitStatus::NotLocal);
        }

        if commit.is_some() {
            let Some(oid) = recorded_oid else {
                return Ok(ClaimGitStatus::Unknown);
            };
            let Some(known) = ctx.known_recorded else {
                return Ok(ClaimGitStatus::Unknown);
            };
            if !known.contains(oid.as_str().as_bytes()) {
                return Ok(ClaimGitStatus::Unknown);
            }
            let mut verified = Vec::new();
            let mut any_unknown = false;
            for &(full, ref_oid, loc) in &candidates {
                match is_ancestor_of(&self.git, &oid, ref_oid)? {
                    Some(true) => verified.push((full, ref_oid, loc)),
                    Some(false) => {}
                    None => any_unknown = true,
                }
            }
            if !verified.is_empty() {
                return self.judge_refs(&verified, ctx, ahead_cache);
            }
            if any_unknown {
                return Ok(ClaimGitStatus::Unknown);
            }
            return self.judge_commit_ahead(&oid, ctx.tips, ahead_cache);
        }

        self.judge_refs(&candidates, ctx, ahead_cache)
    }

    fn judge_refs(
        &self,
        candidates: &[(&str, &Oid, RefLocation)],
        ctx: &JudgeContext<'_>,
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        let mut best: Option<(u64, &str, &Oid)> = None;
        let mut any_unknown = false;
        for &(full, oid, _) in candidates {
            let Some(count) = self.ahead_cached(ctx.tips, oid, ahead_cache)? else {
                any_unknown = true;
                continue;
            };
            if best.is_none_or(|(best_count, _, _)| count > best_count) {
                best = Some((count, full, oid));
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
        if any_unknown {
            return Ok(ClaimGitStatus::Unknown);
        }
        let landed_ref = candidates
            .iter()
            .find_map(|&(full, oid, _)| Some((full, oid, ctx.landed.get(oid)?)))
            .or_else(|| Some((best_ref, best_oid, ctx.landed.get(best_oid)?)));
        if let Some((full, oid, entry)) = landed_ref {
            return Ok(ClaimGitStatus::Landed {
                merge_commit: entry.merge_commit.clone(),
                ahead: None,
                observed_ref: Some(short_ref(full).to_owned()),
                observed_commit: Some(oid.as_str().to_owned()),
            });
        }
        Ok(ClaimGitStatus::OnBase {
            ref_name: Some(short_ref(best_ref).to_owned()),
        })
    }

    fn judge_detached(
        &self,
        commit: Option<&str>,
        ctx: &JudgeContext<'_>,
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        let Some(oid) = commit.and_then(Oid::parse) else {
            return Ok(ClaimGitStatus::Unknown);
        };
        if let Some(entry) = ctx.landed.get(&oid) {
            return Ok(ClaimGitStatus::Landed {
                merge_commit: entry.merge_commit.clone(),
                ahead: None,
                observed_ref: None,
                observed_commit: None,
            });
        }
        let Some(known) = ctx.known_recorded else {
            return Ok(ClaimGitStatus::Unknown);
        };
        if !known.contains(oid.as_str().as_bytes()) {
            return Ok(ClaimGitStatus::NotLocal);
        }
        self.judge_commit_ahead(&oid, ctx.tips, ahead_cache)
    }

    fn judge_commit_ahead(
        &self,
        oid: &Oid,
        tips: &[Oid],
        ahead_cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<ClaimGitStatus, Error> {
        match self.ahead_cached(tips, oid, ahead_cache)? {
            Some(0) => Ok(ClaimGitStatus::OnBase { ref_name: None }),
            Some(commits) => Ok(ClaimGitStatus::Ahead {
                commits,
                ref_name: None,
            }),
            None => Ok(ClaimGitStatus::Unknown),
        }
    }

    fn best_post_merge_ahead(
        &self,
        tips: &[Oid],
        candidates: &[(&str, &Oid, RefLocation)],
        cache: &mut HashMap<Oid, Option<u64>>,
    ) -> Result<Option<PostMergeAhead>, Error> {
        let mut best: Option<PostMergeAhead> = None;
        for &(full, oid, location) in candidates {
            let Some(commits) = self.ahead_cached(tips, oid, cache)? else {
                continue;
            };
            if commits == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|prev| commits > prev.commits) {
                best = Some(PostMergeAhead {
                    commits,
                    ref_name: short_ref(full).to_owned(),
                    location,
                });
            }
        }
        Ok(best)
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
        let count = count_ahead(&self.git, tips, oid)?;
        cache.insert(oid.clone(), count);
        Ok(count)
    }
}
