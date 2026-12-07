use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::{Edges, EpicProgress, IssueLeverage, SortOrder};
use beadroll_core::recap::encode_cursor;
use beadroll_core::state::{Claim, HydratedIssue, Issue, Provisional, State, ThreadKey, Tip};
use beadroll_core::text::{repr, str_of};
use beadroll_core::time::event_time;
use beadroll_core::view::Brief;
use beadroll_store::{
    Actor, DefaultBranch, Holder, Label, MetadataRead, OtherThreads, Workspace, current_branch,
    machine_aliases, projection,
};
use beadroll_sync::unpublished_count;

use super::output::visible;
use crate::commands::{Failure, leverage_tag, need_tracker};

const NAMED: usize = 5;
const TOP_READY: usize = 3;
const EXAMINED: usize = 50;

pub(crate) struct Reader<'a> {
    pub(crate) actor: &'a Actor,
    pub(crate) me: &'a Label,
    pub(crate) replica: Option<&'a str>,
    pub(crate) now: f64,
}

pub(crate) struct ElsewhereClaim {
    pub(crate) id: String,
    pub(crate) owner: String,
    pub(crate) state: &'static str,
    pub(crate) branch: Option<String>,
    pub(crate) last_activity: String,
    pub(crate) idle_minutes: Option<Int>,
    pub(crate) merged: bool,
}

impl From<ElsewhereClaim> for Value {
    fn from(claim: ElsewhereClaim) -> Value {
        Fields::new()
            .with("id", claim.id)
            .with("owner", claim.owner)
            .with("state", claim.state)
            .with("branch", claim.branch)
            .with("last_activity", claim.last_activity)
            .with("idle_minutes", claim.idle_minutes)
            .with("merged", claim.merged)
            .into_value()
    }
}

pub(crate) struct PeerClaim {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) owner: String,
    pub(crate) machine: String,
    pub(crate) branch: Option<String>,
    pub(crate) last_activity: String,
    pub(crate) idle_minutes: Option<Int>,
}

impl From<PeerClaim> for Value {
    fn from(peer: PeerClaim) -> Value {
        Fields::new()
            .with("id", peer.id)
            .with("title", peer.title)
            .with("owner", peer.owner)
            .with("machine", peer.machine)
            .with("branch", peer.branch)
            .with("last_activity", peer.last_activity)
            .with("idle_minutes", peer.idle_minutes)
            .into_value()
    }
}

pub(crate) struct BranchMatch {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) status: String,
    pub(crate) owner: Option<String>,
}

impl From<BranchMatch> for Value {
    fn from(item: BranchMatch) -> Value {
        Fields::new()
            .with("id", item.id)
            .with("title", item.title)
            .with("status", item.status)
            .with_some("owner", item.owner)
            .into_value()
    }
}

pub(crate) struct MergedIssue {
    pub(crate) id: String,
    pub(crate) branch: Option<String>,
    pub(crate) commit: Option<String>,
}

impl From<MergedIssue> for Value {
    fn from(issue: MergedIssue) -> Value {
        Fields::new()
            .with("id", issue.id)
            .with("branch", issue.branch)
            .with("commit", issue.commit)
            .into_value()
    }
}

#[derive(Default)]
pub(crate) struct Anomalies {
    pub(crate) conflicts: Vec<String>,
    pub(crate) cycles: usize,
    pub(crate) integrity: usize,
    pub(crate) waiting_attempts: usize,
}

impl From<Anomalies> for Value {
    fn from(anomalies: Anomalies) -> Value {
        Fields::new()
            .with("conflicts", anomalies.conflicts)
            .with("cycles", anomalies.cycles as i64)
            .with("integrity", anomalies.integrity as i64)
            .with("waiting_attempts", anomalies.waiting_attempts as i64)
            .into_value()
    }
}

pub(crate) struct ReadyPreview {
    pub(crate) brief: Brief,
    pub(crate) leverage: IssueLeverage,
}

impl From<ReadyPreview> for Value {
    fn from(item: ReadyPreview) -> Value {
        item.brief
            .into_fields()
            .with("leverage", Value::from(&item.leverage))
            .into_value()
    }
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
    let mut proj = projection(ws)?;
    need_tracker(proj.state())?;
    let others = (reader.replica).and_then(|replica| reader.actor.other_threads(replica));
    let examined = candidates(proj.state(), reader.me, others.as_ref());
    let (cursor, st) = if beadroll_store::read_texts(ws, proj.state_mut(), examined.iter().copied())
    {
        let cursor = encode_cursor(proj.placed_heads());
        (cursor, proj.into_state())
    } else {
        let journal = beadroll_store::load_journal(ws)?;
        let fresh = beadroll_core::projection::project(journal)
            .map_err(beadroll_store::ViewError::KeySpace)?;
        let cursor = encode_cursor(fresh.placed_heads());
        (cursor, fresh.into_state())
    };
    let st = beadroll_store::pending_listed(ws, st)?;
    need_tracker(&st)?;
    let examined = candidates(&st, reader.me, others.as_ref());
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
    let leverage = st.leverage();
    let readiness = leverage.readiness();
    let mut ready_issues: Vec<&Issue> = st.issues().filter(|i| st.is_ready(readiness, i)).collect();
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
    let anomalies = collect_anomalies(&st);
    let summary = tracker_summary(ws, &st, reader.me, ready_count)?;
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
) -> Result<TrackerSummary, Failure> {
    let held_issues: Vec<&Issue> = st
        .issues()
        .filter(|i| i.claim().is_some_and(|c| me.is(&c.owner)))
        .collect();
    let held_keys: Vec<&str> = held_issues.iter().map(|i| i.key()).collect();
    let held_by_me: Vec<Brief> = held_issues.iter().map(|i| st.brief(i)).collect();
    let waiting: usize = st.issues().map(|i| i.unconfirmed().len()).sum();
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
        let key = ThreadKey {
            machine: held.machine.to_string(),
            agent: held.agent.as_deref().map(str::to_owned),
            thread: held.thread.as_deref().map(str::to_owned),
        };
        let last = st.last_by_thread().get(&key).copied().unwrap_or(held.id);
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

fn collect_anomalies(st: &State) -> Anomalies {
    let conflicts: Vec<String> = st
        .issues_by_key()
        .into_iter()
        .filter(|i| !st.disputed_fields(i).is_empty())
        .map(|i| i.key().to_owned())
        .collect();
    let cycles = st.cycles(Edges::Blocking).len();
    let integrity = st.integrity().len();
    let waiting_attempts = st.issues().map(|i| i.unconfirmed().len()).sum();
    Anomalies {
        conflicts,
        cycles,
        integrity,
        waiting_attempts,
    }
}

fn branch_match_line(branch: &str, matches: &[BranchMatch]) -> String {
    let names: Vec<String> = matches
        .iter()
        .map(|m| match &m.owner {
            Some(owner) => format!("{} ({owner})", m.id),
            None => format!("{} ({})", m.id, m.status),
        })
        .collect();
    format!(
        "On branch {}: matches {}.",
        visible(branch),
        listed(names, "bead show")
    )
}

fn peers_line(peers: &[PeerClaim]) -> String {
    let names: Vec<String> = peers
        .iter()
        .map(|p| {
            let mut parts = vec![p.owner.clone()];
            if let Some(b) = &p.branch {
                parts.push(visible(b));
            }
            if let Some(idle) = &p.idle_minutes {
                parts.push(format!("idle {}", span(idle.as_i128() as f64)));
            }
            format!("{} ({})", p.id, parts.join(", "))
        })
        .collect();
    format!("Active peers: {}.", listed(names, "bead claims"))
}

fn anomalies_line(anomalies: &Anomalies) -> Option<String> {
    let mut parts = Vec::new();
    if !anomalies.conflicts.is_empty() {
        parts.push(format!(
            "{} conflicted (bead conflicts)",
            anomalies.conflicts.len()
        ));
    }
    if anomalies.cycles > 0 {
        parts.push(format!(
            "{} blocking cycle(s) (bead dep cycles)",
            anomalies.cycles
        ));
    }
    if anomalies.integrity > 0 {
        parts.push(format!(
            "{} integrity problem(s) (bead info)",
            anomalies.integrity
        ));
    }
    (!parts.is_empty()).then(|| format!("Attention: {}.", parts.join(", ")))
}

fn epics_line(epics: &[EpicProgress]) -> String {
    let names: Vec<String> = epics
        .iter()
        .map(|e| {
            format!(
                "{} [P{}] {}/{} done ({} ready, {} held)",
                e.id, e.priority, e.done, e.total, e.ready, e.held
            )
        })
        .collect();
    format!("Epics: {}.", listed(names, "bead tree"))
}

fn top_ready_line(issues: &[&Issue], previews: &[ReadyPreview]) -> String {
    let names: Vec<String> = issues
        .iter()
        .zip(previews)
        .map(|(issue, preview)| {
            let tag = leverage_tag(issue, &preview.leverage)
                .map(|t| format!(" [{t}]"))
                .unwrap_or_default();
            format!(
                "{} [P{}] {}{tag}",
                preview.brief.id,
                issue.priority(),
                preview.brief.title_text()
            )
        })
        .collect();
    format!("Top ready: {}.", names.join(", "))
}

struct Elsewhere<'s> {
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

    fn merged(&self, merged: &[&Issue]) -> bool {
        (merged.iter()).any(|issue| issue.uid() == self.issue.uid())
    }

    fn named(&self, merged: &[&Issue], now: f64) -> String {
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

fn span(minutes: f64) -> String {
    if minutes < 60.0 {
        format!("{minutes:.0}m")
    } else if minutes < 2880.0 {
        format!("{:.0}h", (minutes / 60.0).trunc())
    } else {
        format!("{:.0}d", (minutes / 1440.0).trunc())
    }
}

fn listed(names: Vec<String>, command: &str) -> String {
    let more = names.len().saturating_sub(NAMED);
    let mut said = names;
    said.truncate(NAMED);
    let mut out = said.join(", ");
    if more > 0 {
        out.push_str(&format!(", and {more} more ({command})"));
    }
    out
}

fn elsewhere_line(
    others: &OtherThreads,
    elsewhere: &[Elsewhere<'_>],
    merged: &[&Issue],
    now: f64,
) -> String {
    let names: Vec<String> = (elsewhere.iter())
        .map(|held| held.named(merged, now))
        .collect();
    let closing = if elsewhere.iter().any(|held| held.merged(merged)) {
        " One marked merged has its work in the default branch: take it over, verify, close."
    } else {
        ""
    };
    format!(
        "Held by other threads of {} on this machine: {}. If one is your earlier session's, \
         continue it: bead takeover ID -r \"same task, new session\".{closing}",
        visible(&others.agent()),
        listed(names, "bead claims"),
    )
}

fn merged_line(merged: &[&Issue]) -> String {
    let names: Vec<String> = (merged.iter())
        .map(|issue| match issue.last_tip() {
            Some(tip) => format!("{} ({})", issue.key(), visible(tip.branch)),
            None => issue.key().to_owned(),
        })
        .collect();
    format!(
        "Merged into the default branch, not closed: {}. Verify and close: bead close ID -r \
         \"what was done\".",
        listed(names, "bead prime --json"),
    )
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
