use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_core::state::{Claim, Issue, State};
use beadroll_store::{ClaimGitStatus, Label, Settings, replica_id, view_after_write};
use beadroll_sync::{
    AttemptEvent, Coordinated, Mode, NetworkMode, coordinated_until_answered, preview_ownership,
};

use super::{
    ClaimActivity, ClaimGitView, ClaimPlace, Context, Failure, Line, Reply, Tone, claim_query,
    git_report, git_view, idle_span,
};
use crate::cli::visible;
use crate::commands::ownership::{
    claim_payload, command_signature, expect_owner, status_conflict_failure,
};
use crate::commands::targets::{state_before_attempt, unresolved_attempt_targets};
use crate::commands::{
    IssueRef, OwnershipArgs, Payload, encodable, holds_nothing, need_tracker, resolve_uid, text,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimMode {
    Preview,
    Apply,
}

pub(crate) struct ReclaimArgs {
    pub(crate) ownership: OwnershipArgs,
    pub(crate) mode: ReclaimMode,
    pub(crate) landed: bool,
    pub(crate) not_local: bool,
    pub(crate) idle: Option<OsString>,
}

struct Selection<'a> {
    args: &'a ReclaimArgs,
    targets: Vec<IssueRef>,
    expect_owner: Option<String>,
    idle: Option<u64>,
    now: f64,
}

struct Candidate {
    uid: EventId,
    claim: EventId,
    owner: String,
    activity: ClaimActivity,
    branch: Option<String>,
    git: Option<ClaimGitView>,
}

impl Candidate {
    fn new(st: &State, issue: &Issue, held: &Claim) -> Self {
        Self {
            uid: issue.uid(),
            claim: held.id,
            owner: held.owner.to_string(),
            activity: ClaimActivity::for_owner(st, held),
            branch: claim_query(issue).branch.map(str::to_owned),
            git: None,
        }
    }

    fn release_place(&self, issue: &Issue) -> Option<Value> {
        // A branch can land after the holder's last tracker write.
        let commit = match self.git.as_ref().map(|git| &git.status) {
            Some(ClaimGitStatus::Landed {
                observed_commit: Some(tip),
                ..
            }) => tip.as_str(),
            _ => issue.confirmed_work_tip()?.commit,
        };
        Some(
            Fields::new()
                .with("branch", self.branch.as_deref())
                .with("commit", commit)
                .into_value(),
        )
    }
}

fn duration_minutes(raw: &OsStr) -> Result<u64, Failure> {
    let invalid = || {
        Failure::new(
            Code::Validation,
            "--idle takes a whole number followed by m, h or d (e.g. 30m, 12h, 7d)",
        )
    };
    let raw = raw.to_str().ok_or_else(invalid)?;
    let (number, unit) = raw
        .split_at_checked(raw.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let factor = match unit {
        "m" => 1,
        "h" => 60,
        "d" => 1440,
        _ => return Err(invalid()),
    };
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .ok_or_else(invalid)
}

impl Selection<'_> {
    fn candidates(
        &self,
        st: &State,
        me: &Label,
        settings: &Settings,
    ) -> Result<Vec<Candidate>, Failure> {
        need_tracker(st)?;
        let explicit = !self.targets.is_empty();
        let issues = if explicit {
            IssueRef::resolve_all(&self.targets, st)?
        } else {
            st.issues_by_key()
        };
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        let mut queries = Vec::new();
        let expected = self.expect_owner.as_deref();
        for issue in issues {
            if explicit {
                if !seen.insert(issue.uid()) {
                    continue;
                }
                if let Some(owner) = expected {
                    expect_owner(issue, owner)?;
                }
            }
            let Some(held) = issue.claim() else {
                if explicit {
                    return Err(Failure::new(
                        Code::Validation,
                        format!("{} has no confirmed claim to reclaim", issue.key()),
                    ));
                }
                continue;
            };
            if me.is(&held.owner) {
                if explicit {
                    return Err(Failure::new(
                        Code::Validation,
                        format!("{} is yours, use `bead release`", issue.key()),
                    ));
                }
                continue;
            }
            if me.holds_provisionally(issue) {
                if explicit {
                    return Err(Failure::new(
                        Code::Validation,
                        format!("release your provisional claim on {} first", issue.key()),
                    ));
                }
                continue;
            }
            let candidate = Candidate::new(st, issue, held);
            if self
                .idle
                .is_some_and(|minutes| candidate.activity.idle_minutes(self.now) < minutes as f64)
            {
                continue;
            }
            queries.push(claim_query(issue));
            candidates.push(candidate);
        }
        let filter_git = self.args.landed || self.args.not_local;
        if let Some(report) = git_report(settings, &queries) {
            for ((candidate, query), status) in
                candidates.iter_mut().zip(queries).zip(report.statuses)
            {
                let matched = !filter_git
                    || (self.args.landed
                        && matches!(status, ClaimGitStatus::Landed { ahead: None, .. }))
                    || (self.args.not_local && status == ClaimGitStatus::NotLocal);
                if matched {
                    candidate.git = git_view(query, status);
                }
            }
        }
        if filter_git {
            candidates.retain(|candidate| candidate.git.is_some());
        }
        for candidate in &candidates {
            let issue = resolve_uid(st, candidate.uid)?;
            if !explicit && let Some(owner) = expected {
                expect_owner(issue, owner)?;
            }
            if st.is_done(issue) {
                return Err(Failure::new(
                    Code::Validation,
                    format!("{} is {}", issue.key(), issue.status()),
                ));
            }
            if st.disputed(issue, Field::Status) {
                return Err(status_conflict_failure(st, issue));
            }
        }
        Ok(candidates)
    }

    fn recognized(
        &self,
        ctx: &Context<'_>,
        events: &[AttemptEvent],
    ) -> Result<Vec<Candidate>, Failure> {
        let first = events.first().ok_or_else(unresolved_attempt_targets)?;
        let past =
            state_before_attempt(ctx.ws, first.id)?.ok_or_else(unresolved_attempt_targets)?;
        let (pairs, remainder) = events.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(unresolved_attempt_targets());
        }
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for [claim, release] in pairs {
            if claim.op != OpName::Claim
                || release.op != OpName::Release
                || claim.issue != release.issue
                || !seen.insert(claim.issue)
            {
                return Err(unresolved_attempt_targets());
            }
            let issue = past
                .issue(claim.issue)
                .ok_or_else(unresolved_attempt_targets)?;
            let held = issue.claim().ok_or_else(unresolved_attempt_targets)?;
            candidates.push(Candidate::new(&past, issue, held));
        }
        if !self.targets.is_empty() {
            let targets = IssueRef::resolve_uids(&self.targets, &past)
                .map_err(|_| unresolved_attempt_targets())?;
            let filtered = self.args.landed || self.args.not_local || self.idle.is_some();
            let mut unique = HashSet::new();
            let requested = targets
                .into_iter()
                .filter(|uid| unique.insert(*uid) && (!filtered || seen.contains(uid)));
            if !requested.eq(candidates.iter().map(|c| c.uid)) {
                return Err(unresolved_attempt_targets());
            }
        }
        Ok(candidates)
    }

    fn answer(&self, st: State, candidates: Vec<Candidate>) -> Result<Reply, Failure> {
        let mut lines = Vec::new();
        let mut issues = Vec::new();
        for candidate in candidates {
            let issue = resolve_uid(&st, candidate.uid)?;
            let verb = match self.args.mode {
                ReclaimMode::Preview => "Would reclaim",
                ReclaimMode::Apply => "Reclaimed",
            };
            let mut line = Line::from(format!("{verb} {} from {}", issue.key(), candidate.owner));
            let place = if let Some(branch) = &candidate.branch {
                line.push(Tone::Dim, format!("  on {}", visible(branch)));
                ClaimPlace::Branched
            } else {
                ClaimPlace::Detached
            };
            if let Some(git) = &candidate.git {
                git.append_human(&mut line, place);
            }
            let idle = idle_span(candidate.activity.idle_minutes(self.now));
            line.push(Tone::Dim, format!("  idle {idle}"));
            if self.args.mode == ReclaimMode::Apply
                && let Some(held) = issue.claim()
            {
                line.push(Tone::Warning, format!("  now held by {}", held.owner));
            }
            lines.push(line);
            let fields = st
                .brief(issue)
                .into_fields()
                .with("owner", candidate.owner)
                .with("claim_branch", candidate.branch)
                .with_some("git", candidate.git.map(ClaimGitView::into_value));
            issues.push(
                candidate
                    .activity
                    .view(self.now)
                    .append_to(fields)
                    .into_value(),
            );
        }
        if issues.is_empty() {
            lines.push("No matching claims".into());
        } else if self.args.mode == ReclaimMode::Preview {
            lines.push(Line::toned(
                Tone::Dim,
                "Dry run. Use --apply to reclaim matching claims.",
            ));
        }
        let result = Fields::new()
            .with("dry_run", self.args.mode == ReclaimMode::Preview)
            .with("count", issues.len() as i64)
            .with("issues", issues)
            .into_value();
        Ok(Reply::new(result, lines).answered_from(st))
    }
}

fn no_remote() -> Failure {
    Failure::new(Code::NoRemote, "reclaim requires a coordination remote")
}

pub(crate) fn reclaim(ctx: &Context<'_>, args: &ReclaimArgs, now: f64) -> Result<Reply, Failure> {
    let own = &args.ownership;
    if own.network == NetworkMode::Offline {
        return Err(Failure::new(
            Code::Validation,
            "reclaim must be coordinated online",
        ));
    }
    let Some(reason) = own.reason.as_deref().filter(|r| !holds_nothing(r)) else {
        return Err(Failure::new(Code::Validation, "reclaim needs --reason"));
    };
    text(reason)?;
    let expect_owner = own.expect_owner.as_deref().map(text).transpose()?;
    let selection = Selection {
        args,
        targets: own.lookup.parse_all(&own.ids)?,
        expect_owner,
        idle: args.idle.as_deref().map(duration_minutes).transpose()?,
        now,
    };
    if selection.targets.is_empty() && !args.landed && !args.not_local && selection.idle.is_none() {
        return Err(Failure::new(
            Code::Usage,
            "reclaim requires IDs or a filter (--landed, --not-local or --idle)",
        ));
    }
    let settings = &ctx.ws.settings;
    if args.mode == ReclaimMode::Preview {
        let st = preview_ownership(ctx.ws, own.remote.as_deref())?.ok_or_else(no_remote)?;
        let me = ctx.actor.label(replica_id(settings)?);
        let candidates = selection.candidates(&st, &me, settings)?;
        return selection.answer(st, candidates);
    }
    let signature = command_signature(ctx.actor, &own.asked, None);
    let mut original = None;
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        own.remote.as_deref(),
        &signature,
        |tx, mode| {
            if mode != Mode::Online {
                return Err(no_remote());
            }
            let me = ctx.actor.label(tx.replica());
            let (st, mut emitter) = tx.lend()?;
            let candidates = selection.candidates(st, &me, settings)?;
            let selected: Vec<_> = candidates.iter().map(|c| (c.uid, c.claim)).collect();
            if original.as_ref().is_some_and(|first| first != &selected) {
                return Err(Failure::new(
                    Code::ExpectationMismatch,
                    "the matching claims changed while reclaiming",
                )
                .with_hint("review the selection again with `bead reclaim --dry-run`"));
            }
            original = Some(selected);
            for candidate in &candidates {
                let uid = candidate.uid;
                let issue = resolve_uid(st, uid)?;
                let data = claim_payload(issue, mode, Some(reason))?;
                encodable(data.valid)?;
                // A takeover supersedes the former holder's concurrent offline endings.
                let claim = emitter.emit_at(OpName::Claim, Some(uid), data.values, None, None)?;
                let release = Payload::ending(Some(reason), Some(claim));
                // Carry the holder's last work through the pair, never the operator's checkout.
                let place = candidate.release_place(issue);
                emitter.emit_at(OpName::Release, Some(uid), release.values, None, place)?;
            }
            Ok(candidates)
        },
    )?;
    let (candidates, accepted) = match done {
        Coordinated::Built { answer, .. } => (answer, None),
        Coordinated::Confirmed { answer, accepted } => (answer, Some(accepted)),
        Coordinated::Recognized(accepted) => (
            selection.recognized(ctx, accepted.events())?,
            Some(accepted),
        ),
    };
    let st = view_after_write(ctx.ws, None, &[])?;
    Ok(selection
        .answer(st, candidates)?
        .retire_on_delivery(accepted))
}
