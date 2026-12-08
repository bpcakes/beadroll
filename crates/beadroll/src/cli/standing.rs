mod render;

use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Value};
use beadroll_core::query::{Edges, EpicProgress, SortOrder};
use beadroll_core::recap::encode_cursor;
use beadroll_core::state::{Claim, HydratedIssue, Issue, Provisional, State, ThreadKey, Tip};
use beadroll_core::text::{repr, str_of};
use beadroll_core::time::event_time;
use beadroll_core::view::Brief;
use beadroll_store::{
    Actor, DefaultBranch, Holder, Label, MetadataRead, OtherThreads, Workspace, current_branch,
    machine_aliases, projection_selecting,
};
use beadroll_sync::unpublished_count;

pub(crate) use self::render::{
    Anomalies, BranchMatch, ElsewhereClaim, MergedIssue, PeerClaim, ReadyPreview,
};
use self::render::{
    anomalies_line, branch_match_line, elsewhere_line, epics_line, merged_line, peers_line, span,
    top_ready_line,
};
use super::output::visible;
use crate::commands::{Failure, need_tracker};

const TOP_READY: usize = 3;
const EXAMINED: usize = 50;

pub(crate) struct Reader<'a> {
    pub(crate) actor: &'a Actor,
    pub(crate) me: &'a Label,
    pub(crate) replica: Option<&'a str>,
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
    let (view, examined) = projection_selecting(ws, |st| {
        need_tracker(st)?;
        let examined = candidates(st, reader.me, others.as_ref());
        Ok::<_, Failure>((examined.clone(), examined))
    })?;
    let cursor = encode_cursor(&view.placed_heads);
    let waiting_attempts = view.pending_attempts;
    let st = view.state;
    let default_branch = DefaultBranch::find(&ws.settings).ok().flatten();
    let merged = merged_work(&st, &examined, default_branch.as_ref());
    let elsewhere = match &others {
        Some(others) => held_elsewhere(&st, others),
        None => Vec::new(),
    };
    let branch_now = current_branch(&ws.settings);
    let branch_matches = matching_branch(&st, branch_now.as_deref(), default_branch.as_ref());
    let aliases = machine_aliases(&ws.settings);
    let active_peers = peer_claims(&st, reader.me, others.as_ref(), &aliases, reader.now);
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
    let summary = tracker_summary(ws, &st, reader.me, ready_count, waiting_attempts)?;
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
        .map(|held| held.to_claim(&merged, reader.now))
        .collect();
    let merged = merged.iter().map(|issue| merged_issue(issue)).collect();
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

fn tracker_summary(
    ws: &Workspace,
    st: &State,
    me: &Label,
    ready: usize,
    waiting: usize,
) -> Result<TrackerSummary, Failure> {
    let held_issues: Vec<&Issue> = st
        .issues()
        .filter(|i| i.claim().is_some_and(|c| me.is(&c.owner)))
        .collect();
    let held_keys: Vec<&str> = held_issues.iter().map(|i| i.key()).collect();
    let held_by_me: Vec<Brief> = held_issues.iter().map(|i| st.brief(i)).collect();
    let prefix = repr(st.prefix().unwrap_or(&Value::Null));
    let mut line = format!(
        "Tracker {prefix}: {ready} ready, {} held by you",
        held_keys.len()
    );
    if !held_keys.is_empty() {
        line.push_str(&format!(" ({})", held_keys.join(", ")));
    }
    let prov_issues: Vec<&Issue> = (st.issues())
        .filter(|i| (i.provisional_claims().iter()).any(|p| me.is(&p.owner)))
        .collect();
    let prov_keys: Vec<&str> = prov_issues.iter().map(|i| i.key()).collect();
    let provisional_by_me: Vec<Brief> = prov_issues.iter().map(|i| st.brief(i)).collect();
    if !prov_keys.is_empty() {
        line.push_str(&format!(
            ", {} claimed provisionally by you, offline and not exclusive ({})",
            prov_keys.len(),
            prov_keys.join(", ")
        ));
    }
    if waiting > 0 {
        line.push_str(&format!(
            ", {waiting} attempt(s) of this machine awaiting the remote"
        ));
    }
    let meta = ws.metadata(MetadataRead::Lenient)?;
    let last_sync = meta.value("last_sync").cloned().unwrap_or(Value::Null);
    let synced = if last_sync.truthy() {
        str_of(&last_sync)
    } else {
        "never".to_owned()
    };
    let (unpublished, unpublished_error) = match unpublished_count(ws) {
        Ok(counted) => (counted, None),
        Err(error) => (None, Some(error.to_string())),
    };
    if let Some(behind) = unpublished.as_ref().filter(|n| **n > Int::from(0)) {
        let plural = if *behind == Int::from(1) { "" } else { "s" };
        line.push_str(&format!(
            ", {behind} event{plural} not yet published: bead sync"
        ));
    } else if let Some(problem) = &unpublished_error {
        line.push_str(&format!(", unpublished count unavailable ({problem})"));
    }
    line.push_str(&format!(". Last sync: {synced}."));
    Ok(TrackerSummary {
        line,
        held_by_me,
        provisional_by_me,
        unpublished,
        unpublished_error,
        last_sync,
    })
}

fn matching_branch(
    st: &State,
    branch: Option<&str>,
    default_branch: Option<&DefaultBranch>,
) -> Vec<BranchMatch> {
    let Some(branch) = branch else {
        return Vec::new();
    };
    if default_branch.is_some_and(|d| d.name() == branch) || matches!(branch, "main" | "master") {
        return Vec::new();
    }
    let mut found: Vec<BranchMatch> = st
        .issues_by_key()
        .into_iter()
        .filter(|i| !st.is_done(i))
        .filter(|i| i.last_tip().is_some_and(|tip| tip.branch == branch))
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

fn peer_claims(
    st: &State,
    me: &Label,
    others: Option<&OtherThreads>,
    aliases: &std::collections::BTreeMap<String, String>,
    now: f64,
) -> Vec<PeerClaim> {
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
        if others.is_some_and(|o| o.thread_of(&holder_of(held)).is_some()) {
            continue;
        }
        let last = st
            .last_by_owner()
            .get(&*held.owner)
            .copied()
            .unwrap_or(held.id);
        let idle = ((now - last.millis() as f64 / 1000.0) / 60.0)
            .trunc()
            .max(0.0);
        let machine = aliases
            .get(&*held.machine)
            .filter(|a| !a.is_empty())
            .map_or(&*held.machine, String::as_str);
        let branch = held
            .where_
            .as_deref()
            .and_then(|p| p.get("branch"))
            .filter(|b| b.truthy())
            .map(str_of);
        peers.push(PeerClaim {
            id: issue.key().to_owned(),
            title: issue.title().to_owned(),
            owner: held.owner.to_string(),
            machine: machine.to_owned(),
            branch,
            last_activity: event_time(last.millis()),
            idle_minutes: Int::from_f64(idle),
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
    let cycles = st.cycles(Edges::Blocking).len();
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
    last: EventId,
}

fn holder_of(claim: &Claim) -> Holder<'_> {
    Holder {
        owner: &claim.owner,
        machine: &claim.machine,
        agent: claim.agent.as_deref(),
        thread: claim.thread.as_deref(),
    }
}

fn offline_holder(offline: &Provisional) -> Holder<'_> {
    Holder {
        owner: &offline.owner,
        machine: &offline.machine,
        agent: offline.agent.as_deref(),
        thread: offline.thread.as_deref(),
    }
}

fn held_elsewhere<'s>(st: &'s State, others: &OtherThreads) -> Vec<Elsewhere<'s>> {
    let mut found = Vec::new();
    for issue in st.issues().filter(|issue| !st.is_done(issue)) {
        let offline = || {
            let mut claims = issue.provisional_claims().iter();
            claims.find(|claim| others.thread_of(&offline_holder(claim)).is_some())
        };
        struct FoundClaim<'s> {
            holder: Holder<'s>,
            claimed: EventId,
            state: &'static str,
        }
        let found_claim = match (issue.claim(), offline()) {
            (Some(claim), _) => FoundClaim {
                holder: holder_of(claim),
                claimed: claim.id,
                state: "confirmed",
            },
            (None, Some(claim)) => FoundClaim {
                holder: offline_holder(claim),
                claimed: claim.id,
                state: "provisional",
            },
            (None, None) => continue,
        };
        let Some(thread) = others.thread_of(&found_claim.holder) else {
            continue;
        };
        let key = ThreadKey {
            machine: found_claim.holder.machine.to_owned(),
            agent: found_claim.holder.agent.map(str::to_owned),
            thread: (!thread.is_empty()).then(|| thread.to_owned()),
        };
        let last = st.last_by_thread().get(&key);
        found.push(Elsewhere {
            issue,
            owner: found_claim.holder.owner,
            state: found_claim.state,
            last: last.copied().unwrap_or(found_claim.claimed),
        });
    }
    found.sort_by(|a, b| {
        (b.last.millis().cmp(&a.last.millis())).then_with(|| a.issue.key().cmp(b.issue.key()))
    });
    found
}

impl Elsewhere<'_> {
    fn idle_minutes(&self, now: f64) -> f64 {
        ((now - self.last.millis() as f64 / 1000.0) / 60.0)
            .trunc()
            .max(0.0)
    }

    pub(super) fn merged(&self, merged: &[&Issue]) -> bool {
        (merged.iter()).any(|issue| issue.uid() == self.issue.uid())
    }

    pub(super) fn named(&self, merged: &[&Issue], now: f64) -> String {
        let mut parts = Vec::new();
        if self.state == "provisional" {
            parts.push("provisional".to_owned());
        }
        if let Some(tip) = self.issue.last_tip() {
            parts.push(visible(tip.branch));
        }
        if self.merged(merged) {
            parts.push("merged".to_owned());
        }
        parts.push(format!("idle {}", span(self.idle_minutes(now))));
        format!("{} ({})", self.issue.key(), parts.join(", "))
    }

    fn to_claim(&self, merged: &[&Issue], now: f64) -> ElsewhereClaim {
        ElsewhereClaim {
            id: self.issue.key().to_owned(),
            owner: self.owner.to_owned(),
            state: self.state,
            branch: self.issue.last_tip().map(|tip| tip.branch.to_owned()),
            last_activity: event_time(self.last.millis()),
            idle_minutes: Int::from_f64(self.idle_minutes(now)),
            merged: self.merged(merged),
        }
    }
}

fn merged_issue(issue: &Issue) -> MergedIssue {
    let tip = issue.last_tip();
    MergedIssue {
        id: issue.key().to_owned(),
        branch: tip.map(|tip| tip.branch.to_owned()),
        commit: tip.map(|tip| tip.commit.to_owned()),
    }
}

fn candidates(st: &State, me: &Label, others: Option<&OtherThreads>) -> Vec<EventId> {
    let ours = |claim: &Claim| {
        me.is(&claim.owner)
            || others.is_some_and(|others| others.thread_of(&holder_of(claim)).is_some())
    };
    let mut found: Vec<&Issue> = (st.issues())
        .filter(|issue| !st.is_done(issue))
        .filter(|issue| issue.tip_since_created().is_some())
        .filter(|issue| issue.claim().is_none_or(ours))
        .collect();
    found.sort_by(|a, b| (b.updated_at().cmp(a.updated_at())).then_with(|| a.key().cmp(b.key())));
    found.truncate(EXAMINED);
    found.into_iter().map(Issue::uid).collect()
}

fn merged_work<'s>(
    st: &'s State,
    examined: &[EventId],
    default: Option<&DefaultBranch>,
) -> Vec<&'s Issue> {
    let Some(default) = default else {
        return Vec::new();
    };
    let worked: Vec<(&Issue, Tip<'_>)> = (examined.iter())
        .filter_map(|uid| st.issue(*uid))
        .filter(|issue| {
            issue
                .hydrated()
                .is_ok_and(HydratedIssue::held_on_last_branch)
        })
        .filter_map(|issue| Some((issue, issue.last_tip()?)))
        .filter(|(_, tip)| tip.branch != default.name())
        .collect();
    if worked.is_empty() {
        return Vec::new();
    }
    let commits: Vec<&str> = worked.iter().map(|(_, tip)| tip.commit).collect();
    let Ok(merged) = default.merged(&commits) else {
        return Vec::new();
    };
    (worked.into_iter().zip(merged))
        .filter(|(_, merged)| *merged)
        .map(|((issue, _), _)| issue)
        .collect()
}
