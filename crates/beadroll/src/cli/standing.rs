mod render;

use std::collections::{BTreeSet, HashMap};

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Int, Value};
use beadroll_core::query::{Edges, EpicProgress, SortOrder};
use beadroll_core::recap::encode_cursor;
use beadroll_core::state::{Claim, Issue, State, WorkTip};
use beadroll_core::text::{repr, str_of};
use beadroll_core::view::Brief;
use beadroll_git::redact_urls_in_text;
use beadroll_store::{
    Actor, DefaultBranch, Holder, Label, LandedCommit, MetadataRead, OtherThreads, Workspace,
    current_branch, machine_aliases, projection_selecting,
};
use beadroll_sync::unpublished_count_strict;

pub(crate) use self::render::{
    Anomalies, BranchMatch, ElsewhereClaim, MergedIssue, PeerClaim, ReadyPreview,
};
use self::render::{
    TrackerLine, anomalies_line, branch_match_line, elsewhere_line, epics_line, merged_line,
    peers_line, span, top_ready_line, tracker_line,
};
use super::output::visible;
use crate::commands::{ClaimActivity, Failure, machine_name, need_tracker};

const TOP_READY: usize = 3;
const EXAMINED: usize = 50;

pub(crate) struct Reader<'a> {
    pub(crate) actor: &'a Actor,
    pub(crate) me: &'a Label,
    pub(crate) replica: Option<ReplicaId>,
    pub(crate) now: f64,
}

pub(crate) struct Standing {
    pub(crate) lines: Vec<String>,
    pub(crate) prefix: Option<String>,
    pub(crate) current_branch: Option<String>,
    pub(crate) branch_matches: Vec<BranchMatch>,
    pub(crate) held_by_me: Vec<Brief>,
    pub(crate) provisional_by_me: Vec<Brief>,
    pub(crate) elsewhere: Vec<ElsewhereClaim>,
    pub(crate) active_peers: Vec<PeerClaim>,
    pub(crate) merged: Vec<MergedIssue>,
    pub(crate) ready_count: usize,
    pub(crate) unpublished: Option<Int>,
    pub(crate) unpublished_error: Option<String>,
    pub(crate) last_sync: Value,
    pub(crate) cursor: String,
    pub(crate) anomalies: Anomalies,
    pub(crate) epics: Vec<EpicProgress>,
    pub(crate) top_ready: Vec<ReadyPreview>,
    pub(crate) state: State,
}

pub(crate) fn standing(ws: &Workspace, reader: &Reader<'_>) -> Result<Standing, Failure> {
    let others = (reader.replica).and_then(|replica| reader.actor.other_threads(replica));
    let (view, ()) = projection_selecting(ws, |st| {
        need_tracker(st)?;
        Ok::<_, Failure>(((), Vec::new()))
    })?;
    let cursor = encode_cursor(&view.placed_heads);
    let waiting_attempts = view.pending_attempts;
    let st = view.state;
    let default_branch = DefaultBranch::find(&ws.settings).ok().flatten();
    let examined = candidates(&st, reader.me, others.as_ref());
    let peer_issues = peer_claim_issues(&st, reader.me, others.as_ref());
    let landed = detect_merged(&st, &examined, &peer_issues, default_branch.as_ref());
    let merged: Vec<&Issue> = examined
        .iter()
        .filter(|uid| landed.contains_key(uid))
        .filter_map(|uid| st.issue(*uid))
        .collect();
    let elsewhere = match &others {
        Some(others) => held_elsewhere(&st, others),
        None => Vec::new(),
    };
    let branch_now = current_branch(&ws.settings);
    let branch_matches = matching_branch(&st, branch_now.as_deref(), default_branch.as_ref());
    let aliases = machine_aliases(&ws.settings);
    let active_peers = peer_claims(&st, &peer_issues, &landed, &aliases, reader.now);
    let readiness = st.readiness();
    let leverage = st.leverage_with(&readiness);
    let mut ready_issues: Vec<&Issue> =
        st.issues().filter(|i| st.is_ready(&readiness, i)).collect();
    let ready_count = ready_issues.len();
    let metrics = leverage.sort_with_metrics(&mut ready_issues, SortOrder::Leverage);
    let top_ready: Vec<ReadyPreview> = ready_issues
        .iter()
        .take(TOP_READY)
        .map(|issue| ReadyPreview {
            brief: st.brief(issue),
            leverage: metrics
                .get(&issue.uid())
                .cloned()
                .unwrap_or_else(|| leverage.of(issue)),
        })
        .collect();
    let epics: Vec<EpicProgress> = leverage.epics().to_vec();
    let anomalies = collect_anomalies(&st, waiting_attempts);
    let summary = tracker_summary(ws, &st, reader.me, ready_count, waiting_attempts);
    let mut lines = vec![summary.line];
    if let Some(branch) = branch_now.as_deref()
        && !branch_matches.is_empty()
    {
        lines.push(branch_match_line(branch, &branch_matches));
    }
    if let Some(others) = others.as_ref().filter(|_| !elsewhere.is_empty()) {
        lines.push(elsewhere_line(others, &elsewhere, &merged, reader.now));
    }
    if !active_peers.is_empty() {
        lines.push(peers_line(&active_peers));
    }
    let unsaid: Vec<&Issue> = (merged.iter().copied())
        .filter(|issue| elsewhere.iter().all(|held| held.issue.uid() != issue.uid()))
        .collect();
    if !unsaid.is_empty() {
        lines.push(merged_line(&unsaid));
    }
    if let Some(note) = anomalies_line(&anomalies) {
        lines.push(note);
    }
    if !epics.is_empty() {
        lines.push(epics_line(&epics));
    }
    if !top_ready.is_empty() {
        lines.push(top_ready_line(&ready_issues, &top_ready));
    }
    let elsewhere = (elsewhere.iter())
        .map(|held| held.to_claim(&merged, &landed, reader.now))
        .collect();
    let merged = merged
        .iter()
        .map(|issue| merged_issue(issue, landed.get(&issue.uid())))
        .collect();
    let prefix = st.prefix().filter(|v| v.truthy()).map(str_of);
    Ok(Standing {
        lines,
        prefix,
        current_branch: branch_now,
        branch_matches,
        held_by_me: summary.held_by_me,
        provisional_by_me: summary.provisional_by_me,
        elsewhere,
        active_peers,
        merged,
        ready_count,
        unpublished: summary.unpublished,
        unpublished_error: summary.unpublished_error,
        last_sync: summary.last_sync,
        cursor,
        anomalies,
        epics,
        top_ready,
        state: st,
    })
}

struct TrackerSummary {
    line: String,
    held_by_me: Vec<Brief>,
    provisional_by_me: Vec<Brief>,
    unpublished: Option<Int>,
    unpublished_error: Option<String>,
    last_sync: Value,
}

pub(super) enum SyncStatus<'a> {
    At(&'a str),
    Never,
    Unknown,
}

fn tracker_summary(
    ws: &Workspace,
    st: &State,
    me: &Label,
    ready: usize,
    waiting: usize,
) -> TrackerSummary {
    let mut held_by_me = Vec::new();
    let mut provisional_by_me = Vec::new();
    for issue in st.issues() {
        if me.claim_id_on(issue).is_some() {
            held_by_me.push(st.brief(issue));
        }
        if me.holds_provisionally(issue) {
            provisional_by_me.push(st.brief(issue));
        }
    }
    let (last_sync, meta_unreadable) = match ws.metadata(MetadataRead::Strict) {
        Ok(meta) => (meta.last_sync(), false),
        Err(_) => (Value::Null, true),
    };
    let synced_at = last_sync.truthy().then(|| str_of(&last_sync));
    let synced = match synced_at.as_deref() {
        Some(stamp) => SyncStatus::At(stamp),
        None if meta_unreadable => SyncStatus::Unknown,
        None => SyncStatus::Never,
    };
    let (unpublished, unpublished_error) = match unpublished_count_strict(ws) {
        Ok(counted) => (counted, None),
        Err(error) => (None, Some(redact_urls_in_text(&error.to_string()))),
    };
    let prefix = repr(st.prefix().unwrap_or(&Value::Null));
    let line = tracker_line(&TrackerLine {
        prefix: &prefix,
        ready,
        held: &held_by_me,
        provisional: &provisional_by_me,
        waiting,
        unpublished: unpublished.as_ref(),
        unpublished_error: unpublished_error.as_deref(),
        synced,
    });
    TrackerSummary {
        line,
        held_by_me,
        provisional_by_me,
        unpublished,
        unpublished_error,
        last_sync,
    }
}

fn matching_branch(
    st: &State,
    branch: Option<&str>,
    default_branch: Option<&DefaultBranch>,
) -> Vec<BranchMatch> {
    let Some(branch) = branch else {
        return Vec::new();
    };
    let is_default = match default_branch {
        Some(default) => default.name() == branch,
        None => matches!(branch, "main" | "master"),
    };
    if is_default {
        return Vec::new();
    }
    let mut found: Vec<BranchMatch> = st
        .issues_by_key()
        .into_iter()
        .filter(|i| !st.is_done(i))
        .filter(|i| effective_branch(i) == Some(branch))
        .map(|i| BranchMatch {
            id: i.key().to_owned(),
            title: i.title().to_owned(),
            status: i.status().to_owned(),
            owner: i.claim().map(|c| c.owner.to_string()),
        })
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

fn effective_branch(issue: &Issue) -> Option<&str> {
    match issue.holder_work_tip() {
        Some(tip) => tip.branch,
        None => issue.last_tip().map(|tip| tip.branch),
    }
}

fn peer_claim_issues<'s>(
    st: &'s State,
    me: &Label,
    others: Option<&OtherThreads>,
) -> Vec<&'s Issue> {
    let mut peers = Vec::new();
    for issue in st.issues_by_key() {
        if st.is_done(issue) {
            continue;
        }
        let Some(held) = issue.claim() else {
            continue;
        };
        if me.is(&held.owner) {
            continue;
        }
        if others.is_some_and(|o| o.thread_of(&Holder::from(held)).is_some()) {
            continue;
        }
        peers.push(issue);
    }
    peers
}

fn peer_claims(
    st: &State,
    peer_issues: &[&Issue],
    landed: &HashMap<EventId, LandedCommit>,
    aliases: &std::collections::BTreeMap<String, String>,
    now: f64,
) -> Vec<PeerClaim> {
    let mut peers = Vec::new();
    for &issue in peer_issues {
        let Some(held) = issue.claim() else {
            continue;
        };
        let branch = match issue.holder_work_tip() {
            Some(tip) => tip.branch.map(str::to_owned),
            None => held.branch(),
        };
        let entry = landed.get(&issue.uid());
        peers.push(PeerClaim {
            id: issue.key().to_owned(),
            title: issue.title().to_owned(),
            owner: held.owner.to_string(),
            machine: machine_name(aliases, &held.machine).to_owned(),
            branch,
            activity: ClaimActivity::for_owner(st, held).view(now),
            merged: entry.is_some(),
            merge_commit: entry.and_then(|info| info.merge_commit.clone()),
        });
    }
    peers
}

fn collect_anomalies(st: &State, waiting_attempts: usize) -> Anomalies {
    let conflicts: Vec<String> = st
        .issues_by_key()
        .into_iter()
        .filter(|i| !st.disputed_fields(i).is_empty())
        .map(|i| i.key().to_owned())
        .collect();
    let active: BTreeSet<EventId> = st
        .issues()
        .filter(|i| !st.is_done(i))
        .map(Issue::uid)
        .collect();
    let cycles = st.cycles_in(Edges::WaitsFor, Some(&active)).len();
    let integrity = st.integrity().len();
    Anomalies {
        conflicts,
        cycles,
        integrity,
        waiting_attempts,
    }
}

pub(super) struct Elsewhere<'s> {
    issue: &'s Issue,
    owner: &'s str,
    state: &'static str,
    activity: ClaimActivity,
}

fn held_elsewhere<'s>(st: &'s State, others: &OtherThreads) -> Vec<Elsewhere<'s>> {
    let mut found = Vec::new();
    for issue in st.issues().filter(|issue| !st.is_done(issue)) {
        let elsewhere = |holder: Holder<'s>, claimed, state| {
            let thread = others.thread_of(&holder)?;
            let activity = ClaimActivity::for_thread(
                st,
                holder.machine,
                holder.agent,
                (!thread.is_empty()).then_some(thread),
                claimed,
            );
            Some(Elsewhere {
                issue,
                owner: holder.owner,
                state,
                activity,
            })
        };
        let other = match issue.claim() {
            Some(claim) => elsewhere(claim.into(), claim.id, "confirmed"),
            None => issue
                .provisional_claims()
                .iter()
                .find_map(|claim| elsewhere(claim.into(), claim.id, "provisional")),
        };
        if let Some(other) = other {
            found.push(other);
        }
    }
    found.sort_by(|a, b| {
        (b.activity.millis().cmp(&a.activity.millis()))
            .then_with(|| a.issue.key().cmp(b.issue.key()))
    });
    found
}

impl Elsewhere<'_> {
    pub(super) fn merged(&self, merged: &[&Issue]) -> bool {
        (merged.iter()).any(|issue| issue.uid() == self.issue.uid())
    }

    pub(super) fn named(&self, merged: &[&Issue], now: f64) -> String {
        let mut parts = Vec::new();
        if self.state == "provisional" {
            parts.push("provisional".to_owned());
        }
        if let Some(branch) = effective_branch(self.issue) {
            parts.push(visible(branch));
        }
        if self.merged(merged) {
            parts.push("merged".to_owned());
        }
        parts.push(format!("idle {}", span(self.activity.idle_minutes(now))));
        format!("{} ({})", self.issue.key(), parts.join(", "))
    }

    fn to_claim(
        &self,
        merged: &[&Issue],
        landed: &HashMap<EventId, LandedCommit>,
        now: f64,
    ) -> ElsewhereClaim {
        let is_merged = self.merged(merged);
        ElsewhereClaim {
            id: self.issue.key().to_owned(),
            owner: self.owner.to_owned(),
            state: self.state,
            branch: effective_branch(self.issue).map(str::to_owned),
            activity: self.activity.view(now),
            merged: is_merged,
            merge_commit: is_merged
                .then(|| landed.get(&self.issue.uid()))
                .flatten()
                .and_then(|entry| entry.merge_commit.clone()),
        }
    }
}

fn merged_issue(issue: &Issue, entry: Option<&LandedCommit>) -> MergedIssue {
    let tip = issue.holder_work_tip();
    MergedIssue {
        id: issue.key().to_owned(),
        branch: tip.and_then(|tip| tip.branch.map(str::to_owned)),
        commit: tip.map(|tip| tip.commit.to_owned()),
        merge_commit: entry.and_then(|info| info.merge_commit.clone()),
    }
}

fn candidates(st: &State, me: &Label, others: Option<&OtherThreads>) -> Vec<EventId> {
    let ours = |claim: &Claim| {
        me.is(&claim.owner)
            || others.is_some_and(|others| others.thread_of(&Holder::from(claim)).is_some())
    };
    let mut found: Vec<&Issue> = (st.issues())
        .filter(|issue| !st.is_done(issue))
        .filter(|issue| issue.holder_work_tip_since_created().is_some())
        .filter(|issue| issue.claim().is_none_or(ours))
        .collect();
    found.sort_by(|a, b| (b.updated_at().cmp(a.updated_at())).then_with(|| a.key().cmp(b.key())));
    found.truncate(EXAMINED);
    found.into_iter().map(Issue::uid).collect()
}

fn detect_merged(
    st: &State,
    examined: &[EventId],
    peer_issues: &[&Issue],
    default: Option<&DefaultBranch>,
) -> HashMap<EventId, LandedCommit> {
    let Some(default) = default else {
        return HashMap::new();
    };
    let mut worked: Vec<(EventId, WorkTip<'_>)> = Vec::new();
    for uid in examined {
        if let Some(issue) = st.issue(*uid)
            && let Some(tip) = issue.holder_work_tip_since_created()
            && tip.branch != Some(default.name())
        {
            worked.push((issue.uid(), tip));
        }
    }
    for &issue in peer_issues {
        if let Some(tip) = issue.holder_work_tip_since_created()
            && tip.branch != Some(default.name())
        {
            worked.push((issue.uid(), tip));
        }
    }
    if worked.is_empty() {
        return HashMap::new();
    }
    let commits: Vec<&str> = worked.iter().map(|(_, tip)| tip.commit).collect();
    let Ok(landed) = default.landed(&commits) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for ((uid, _), entry) in worked.into_iter().zip(landed) {
        if let Some(entry) = entry {
            out.insert(uid, entry);
        }
    }
    out
}
