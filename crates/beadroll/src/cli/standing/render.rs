use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::{EpicProgress, IssueLeverage};
use beadroll_core::state::Issue;
use beadroll_core::view::Brief;
use beadroll_store::OtherThreads;

use super::super::output::visible;
use super::Elsewhere;
use crate::commands::leverage_tag;

const NAMED: usize = 5;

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
            if let Some(idle) = &p.idle_minutes {
                parts.push(format!("idle {}", span(idle.as_i128() as f64)));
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

pub(super) fn span(minutes: f64) -> String {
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

pub(super) fn elsewhere_line(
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

pub(super) fn merged_line(merged: &[&Issue]) -> String {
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
