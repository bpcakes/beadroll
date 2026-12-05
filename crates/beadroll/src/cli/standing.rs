use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::{Claim, HydratedIssue, Issue, Provisional, State, ThreadKey, Tip};
use beadroll_core::text::{repr, str_of};
use beadroll_core::time::event_time;
use beadroll_store::{
    Actor, DefaultBranch, Holder, Label, MetadataRead, OtherThreads, Workspace, view_outline,
};
use beadroll_sync::unpublished_count;

use super::output::visible;
use crate::commands::{Failure, need_tracker, texts_in};

const NAMED: usize = 5;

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

pub(crate) struct Standing {
    pub(crate) lines: Vec<String>,
    pub(crate) elsewhere: Vec<ElsewhereClaim>,
    pub(crate) merged: Vec<MergedIssue>,
    pub(crate) state: State,
}

pub(crate) fn standing(ws: &Workspace, reader: &Reader<'_>) -> Result<Standing, Failure> {
    let st = view_outline(ws)?;
    need_tracker(&st)?;
    let others = (reader.replica).and_then(|replica| reader.actor.other_threads(replica));
    let examined = candidates(&st, reader.me, others.as_ref());
    let st = texts_in(ws, st, examined.iter().copied())?;
    let examined = candidates(&st, reader.me, others.as_ref());
    let merged = merged_work(ws, &st, &examined);
    let elsewhere = match &others {
        Some(others) => held_elsewhere(&st, others),
        None => Vec::new(),
    };
    let mut lines = vec![tracker_line(ws, &st, reader.me)?];
    if let Some(others) = others.as_ref().filter(|_| !elsewhere.is_empty()) {
        lines.push(elsewhere_line(others, &elsewhere, &merged, reader.now));
    }
    let unsaid: Vec<&Issue> = (merged.iter().copied())
        .filter(|issue| elsewhere.iter().all(|held| held.issue.uid() != issue.uid()))
        .collect();
    if !unsaid.is_empty() {
        lines.push(merged_line(&unsaid));
    }
    let elsewhere = (elsewhere.iter())
        .map(|held| held.to_claim(&merged, reader.now))
        .collect();
    let merged = merged.iter().map(|issue| merged_issue(issue)).collect();
    Ok(Standing {
        lines,
        elsewhere,
        merged,
        state: st,
    })
}

fn tracker_line(ws: &Workspace, st: &State, me: &Label) -> Result<String, Failure> {
    let held: Vec<&str> = st
        .issues()
        .filter(|i| i.claim().is_some_and(|c| me.is(&c.owner)))
        .map(|i| i.key())
        .collect();
    let readiness = st.readiness();
    let ready = st.issues().filter(|i| st.is_ready(&readiness, i)).count();
    let waiting: usize = st.issues().map(|i| i.unconfirmed().len()).sum();
    let prefix = repr(st.prefix().unwrap_or(&Value::Null));
    let mut line = format!(
        "Tracker {prefix}: {ready} ready, {} held by you",
        held.len()
    );
    if !held.is_empty() {
        line.push_str(&format!(" ({})", held.join(", ")));
    }
    let provisional: Vec<&str> = (st.issues())
        .filter(|i| (i.provisional_claims().iter()).any(|p| me.is(&p.owner)))
        .map(|i| i.key())
        .collect();
    if !provisional.is_empty() {
        line.push_str(&format!(
            ", {} claimed provisionally by you, offline and not exclusive ({})",
            provisional.len(),
            provisional.join(", ")
        ));
    }
    if waiting > 0 {
        line.push_str(&format!(
            ", {waiting} attempt(s) of this machine awaiting the remote"
        ));
    }
    let meta = ws.metadata(MetadataRead::Lenient)?;
    let synced = meta
        .value("last_sync")
        .filter(|v| v.truthy())
        .map_or_else(|| "never".to_owned(), str_of);
    if let Ok(Some(behind)) = unpublished_count(ws)
        && behind > Int::from(0)
    {
        let plural = if behind == Int::from(1) { "" } else { "s" };
        line.push_str(&format!(
            ", {behind} event{plural} not yet published: bead sync"
        ));
    }
    line.push_str(&format!(". Last sync: {synced}."));
    Ok(line)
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

fn merged_work<'s>(ws: &Workspace, st: &'s State, examined: &[EventId]) -> Vec<&'s Issue> {
    let worked: Vec<(&Issue, Tip<'_>)> = (examined.iter())
        .filter_map(|uid| st.issue(*uid))
        .filter(|issue| {
            issue
                .hydrated()
                .is_ok_and(HydratedIssue::held_on_last_branch)
        })
        .filter_map(|issue| Some((issue, issue.last_tip()?)))
        .collect();
    if worked.is_empty() {
        return Vec::new();
    }
    let Ok(Some(default)) = DefaultBranch::find(&ws.settings) else {
        return Vec::new();
    };
    let worked: Vec<(&Issue, Tip<'_>)> = (worked.into_iter())
        .filter(|(_, tip)| tip.branch != default.name())
        .collect();
    let commits: Vec<&str> = worked.iter().map(|(_, tip)| tip.commit).collect();
    let Ok(merged) = default.merged(&commits) else {
        return Vec::new();
    };
    (worked.into_iter().zip(merged))
        .filter(|(_, merged)| *merged)
        .map(|((issue, _), _)| issue)
        .collect()
}
