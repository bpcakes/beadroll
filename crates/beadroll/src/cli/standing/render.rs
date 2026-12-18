use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::{EpicProgress, IssueLeverage};
use beadroll_core::state::Issue;
use beadroll_core::view::Brief;
use beadroll_store::OtherThreads;

use super::super::output::visible;
use super::landed::MergedEntry;
use super::{Elsewhere, SyncStatus};
use crate::commands::{ActivityView, idle_span, leverage_tag};

const NAMED: usize = 5;

pub(crate) struct ElsewhereClaim {
    pub(crate) id: String,
    pub(crate) owner: String,
    pub(crate) state: &'static str,
    pub(crate) branch: Option<String>,
    pub(crate) activity: ActivityView,
    pub(crate) merged: bool,
    pub(crate) merge_commit: Option<String>,
}

impl From<ElsewhereClaim> for Value {
    fn from(claim: ElsewhereClaim) -> Value {
        let fields = Fields::new()
            .with("id", claim.id)
            .with("owner", claim.owner)
            .with("state", claim.state)
            .with("branch", claim.branch);
        claim
            .activity
            .append_to(fields)
            .with("merged", claim.merged)
            .with_some("merge_commit", claim.merge_commit)
            .into_value()
    }
}

pub(crate) struct PeerClaim {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) owner: String,
    pub(crate) machine: String,
    pub(crate) branch: Option<String>,
    pub(crate) activity: ActivityView,
    pub(crate) merged: bool,
    pub(crate) merge_commit: Option<String>,
}

impl From<PeerClaim> for Value {
    fn from(peer: PeerClaim) -> Value {
        let fields = Fields::new()
            .with("id", peer.id)
            .with("title", peer.title)
            .with("owner", peer.owner)
            .with("machine", peer.machine)
            .with("branch", peer.branch);
        peer.activity
            .append_to(fields)
            .with("merged", peer.merged)
            .with_some("merge_commit", peer.merge_commit)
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
    pub(crate) merge_commit: Option<String>,
}

impl From<MergedIssue> for Value {
    fn from(issue: MergedIssue) -> Value {
        Fields::new()
            .with("id", issue.id)
            .with("branch", issue.branch)
            .with("commit", issue.commit)
            .with_some("merge_commit", issue.merge_commit)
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
    pub(crate) landed: bool,
}

impl From<ReadyPreview> for Value {
    fn from(item: ReadyPreview) -> Value {
        item.brief
            .into_fields()
            .with("leverage", Value::from(&item.leverage))
            .with_some("landed", item.landed.then_some(Value::Bool(true)))
            .into_value()
    }
}

pub(super) struct StandingLines<'a> {
    pub(super) summary_line: String,
    pub(super) branch_now: Option<&'a str>,
    pub(super) branch_matches: &'a [BranchMatch],
    pub(super) others: Option<&'a OtherThreads>,
    pub(super) elsewhere: &'a [Elsewhere<'a>],
    pub(super) active_peers: &'a [PeerClaim],
    pub(super) merged: &'a [MergedEntry<'a>],
    pub(super) anomalies: &'a Anomalies,
    pub(super) epics: &'a [EpicProgress],
    pub(super) top_ready_issues: &'a [&'a Issue],
    pub(super) top_ready: &'a [ReadyPreview],
    pub(super) now: f64,
}

pub(super) fn build_lines(info: &StandingLines<'_>) -> Vec<String> {
    let mut lines = vec![info.summary_line.clone()];
    if let Some(branch) = info.branch_now
        && !info.branch_matches.is_empty()
    {
        lines.push(branch_match_line(branch, info.branch_matches));
    }
    if let Some(others) = info.others.filter(|_| !info.elsewhere.is_empty()) {
        lines.push(elsewhere_line(others, info.elsewhere, info.now));
    }
    if !info.active_peers.is_empty() {
        lines.push(peers_line(info.active_peers));
    }
    let unsaid: Vec<(&Issue, Option<&str>)> = info
        .merged
        .iter()
        .filter(|entry| {
            !info.elsewhere.iter().any(|held| {
                held.issue.uid() == entry.issue.uid()
                    && held.is_merged()
                    && Some(held.claim_id) == entry.claim_id
            })
        })
        .map(|entry| (entry.issue, entry.tip.branch.as_deref()))
        .collect();
    if !unsaid.is_empty() {
        lines.push(merged_line(&unsaid));
    }
    if let Some(note) = anomalies_line(info.anomalies) {
        lines.push(note);
    }
    if !info.epics.is_empty() {
        lines.push(epics_line(info.epics));
    }
    if !info.top_ready.is_empty() {
        lines.push(top_ready_line(info.top_ready_issues, info.top_ready));
    }
    lines
}

pub(super) struct TrackerLine<'a> {
    pub(super) prefix: &'a str,
    pub(super) ready: usize,
    pub(super) ready_excluded: usize,
    pub(super) held: &'a [Brief],
    pub(super) provisional: &'a [Brief],
    pub(super) waiting: usize,
    pub(super) unpublished: Option<&'a Int>,
    pub(super) unpublished_error: Option<&'a str>,
    pub(super) synced: SyncStatus<'a>,
}

fn append_keys(line: &mut String, issues: &[Brief]) {
    if let Some((first, rest)) = issues.split_first() {
        line.push_str(" (");
        line.push_str(&first.id);
        for issue in rest {
            line.push_str(", ");
            line.push_str(&issue.id);
        }
        line.push(')');
    }
}

pub(super) fn tracker_line(info: &TrackerLine<'_>) -> String {
    let mut line = format!("Tracker {}: {} ready", info.prefix, info.ready);
    if info.ready_excluded > 0 {
        line.push_str(&format!(
            " ({} excluded by config; --include-excluded)",
            info.ready_excluded
        ));
    }
    line.push_str(&format!(", {} held by you", info.held.len()));
    append_keys(&mut line, info.held);
    if !info.provisional.is_empty() {
        line.push_str(&format!(
            ", {} claimed provisionally by you, offline and not exclusive",
            info.provisional.len()
        ));
        append_keys(&mut line, info.provisional);
    }
    if info.waiting > 0 {
        line.push_str(&format!(
            ", {} attempt(s) of this machine awaiting the remote",
            info.waiting
        ));
    }
    if let Some(behind) = info.unpublished.filter(|n| **n > Int::from(0)) {
        let plural = if *behind == Int::from(1) { "" } else { "s" };
        line.push_str(&format!(
            ", {behind} event{plural} not yet published: bead sync"
        ));
    } else if let Some(problem) = info.unpublished_error {
        line.push_str(&format!(", unpublished count unavailable ({problem})"));
    }
    let synced = match info.synced {
        SyncStatus::At(stamp) => stamp,
        SyncStatus::Never => "never",
        SyncStatus::Unknown => "unknown",
    };
    line.push_str(&format!(". Last sync: {synced}."));
    line
}

pub(super) fn branch_match_line(branch: &str, matches: &[BranchMatch]) -> String {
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
        listed(names, "bead prime --json")
    )
}

pub(super) fn peers_line(peers: &[PeerClaim]) -> String {
    let names: Vec<String> = peers
        .iter()
        .map(|p| {
            let mut parts = vec![p.owner.clone()];
            if let Some(b) = &p.branch {
                parts.push(visible(b));
            }
            if p.merged {
                parts.push("merged".to_owned());
            }
            if let Some(idle) = &p.activity.idle_minutes {
                parts.push(format!("idle {}", idle_span(idle.as_i128() as f64)));
            }
            format!("{} ({})", p.id, parts.join(", "))
        })
        .collect();
    format!("Active peers: {}.", listed(names, "bead claims"))
}

pub(super) fn anomalies_line(anomalies: &Anomalies) -> Option<String> {
    let mut parts = Vec::new();
    if !anomalies.conflicts.is_empty() {
        parts.push(format!(
            "{} conflicted (bead conflicts)",
            anomalies.conflicts.len()
        ));
    }
    if anomalies.cycles > 0 {
        parts.push(format!(
            "{} dependency cycle(s) (bead dep cycles)",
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

pub(super) fn epics_line(epics: &[EpicProgress]) -> String {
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

pub(super) fn top_ready_line(issues: &[&Issue], previews: &[ReadyPreview]) -> String {
    let names: Vec<String> = issues
        .iter()
        .zip(previews)
        .map(|(issue, preview)| {
            let tag = leverage_tag(issue, &preview.leverage)
                .map(|t| format!(" [{t}]"))
                .unwrap_or_default();
            let landed = if preview.landed { " [landed]" } else { "" };
            format!(
                "{} [P{}] {}{tag}{landed}",
                preview.brief.id,
                issue.priority(),
                preview.brief.title_text()
            )
        })
        .collect();
    format!("Top ready: {}.", names.join(", "))
}

pub(super) fn span(minutes: f64) -> String {
    idle_span(minutes)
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

pub(super) fn elsewhere_line(
    others: &OtherThreads,
    elsewhere: &[Elsewhere<'_>],
    now: f64,
) -> String {
    let names: Vec<String> = (elsewhere.iter()).map(|held| held.named(now)).collect();
    let closing = if elsewhere.iter().any(Elsewhere::is_merged) {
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

pub(super) fn merged_line(merged: &[(&Issue, Option<&str>)]) -> String {
    let names: Vec<String> = (merged.iter())
        .map(|(issue, branch)| match branch {
            Some(branch) => format!("{} ({})", issue.key(), visible(branch)),
            None => issue.key().to_owned(),
        })
        .collect();
    format!(
        "Merged into the default branch, not closed: {}. Verify and close: bead close ID -r \
         \"what was done\".",
        listed(names, "bead prime --json"),
    )
}
