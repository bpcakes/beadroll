mod git;
mod reclaim;

pub(crate) use reclaim::{ReclaimArgs, ReclaimMode, reclaim};

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::{Claim, ClaimLocation, Issue, State, ThreadKey};
use beadroll_core::text::str_of;
use beadroll_core::time::event_time;
use beadroll_store::{
    ClaimGitStatus, ClaimQuery, ClaimStatusReport, DefaultBranch, DefaultRefInfo, MetadataRead,
    Settings, machine_aliases,
};

use self::git::{ClaimGitView, ClaimPlace, git_footer_line, git_info_value};
use super::{Context, Failure, Line, Reply, Tone, machine_name};
use crate::cli::visible;

pub(super) struct IssueOwners<'a> {
    pub(super) confirmed: Option<&'a str>,
    pub(super) branch: Option<String>,
    provisional: Vec<&'a str>,
}

impl<'a> IssueOwners<'a> {
    pub(super) fn of(issue: &'a Issue) -> Self {
        let (confirmed, branch) = match issue.claim() {
            Some(held) => (
                Some(held.owner.as_ref()),
                issue
                    .confirmed_location()
                    .and_then(ClaimLocation::branch)
                    .map(str::to_owned),
            ),
            None => (None, issue.where_branch()),
        };
        let mut provisional: Vec<_> = issue
            .provisional_claims()
            .iter()
            .map(|held| held.owner.as_ref())
            .collect();
        provisional.sort_unstable();
        provisional.dedup();
        Self {
            confirmed,
            branch,
            provisional,
        }
    }

    pub(super) fn provisional_note(&self) -> Option<String> {
        (!self.provisional.is_empty())
            .then(|| format!(" (provisional: {})", self.provisional.join(", ")))
    }

    pub(super) fn append_to(self, fields: Fields) -> Fields {
        fields
            .with_some("claim_owner", self.confirmed)
            .with_non_empty("provisional_owners", self.provisional)
            .with_some("branch", self.branch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimActivity {
    last: EventId,
}

impl ClaimActivity {
    pub(crate) fn for_thread(
        st: &State,
        machine: &str,
        agent: Option<&str>,
        thread: Option<&str>,
        fallback: EventId,
    ) -> ClaimActivity {
        let key = ThreadKey {
            machine: machine.to_owned(),
            agent: agent.map(str::to_owned),
            thread: thread.map(str::to_owned),
        };
        let last = st.last_by_thread().get(&key).copied().unwrap_or(fallback);
        ClaimActivity { last }
    }

    pub(crate) fn for_owner(st: &State, held: &Claim) -> Self {
        let last = st
            .last_by_owner()
            .get(&*held.owner)
            .copied()
            .unwrap_or(held.id);
        Self { last }
    }

    pub(crate) fn millis(self) -> u64 {
        self.last.millis()
    }

    pub(crate) fn idle_minutes(self, now: f64) -> f64 {
        ((now - self.last.millis() as f64 / 1000.0) / 60.0)
            .trunc()
            .max(0.0)
    }

    pub(crate) fn view(self, now: f64) -> ActivityView {
        ActivityView {
            time: event_time(self.millis()),
            idle_minutes: Int::from_f64(self.idle_minutes(now)),
        }
    }
}

pub(crate) struct ActivityView {
    time: String,
    pub(crate) idle_minutes: Option<Int>,
}

impl ActivityView {
    pub(crate) fn append_to(self, fields: Fields) -> Fields {
        fields
            .with("last_activity", self.time)
            .with("idle_minutes", self.idle_minutes)
    }
}

pub(crate) fn idle_span(minutes: f64) -> String {
    if minutes < 60.0 {
        format!("{minutes:.0}m")
    } else if minutes < 2880.0 {
        format!("{:.0}h", (minutes / 60.0).trunc())
    } else {
        format!("{:.0}d", (minutes / 1440.0).trunc())
    }
}

struct ConfirmedClaim {
    id: String,
    title: Value,
    owner: String,
    machine: String,
    agent: Option<String>,
    thread: Option<String>,
    generation: Int,
    since: String,
    branch: Value,
    commit: Option<String>,
    activity: ActivityView,
    git: Option<ClaimGitView>,
}

struct PendingClaim {
    id: String,
    title: Value,
    owner: Value,
    since: Value,
    state: String,
}

enum ClaimEntry {
    Confirmed(Box<ConfirmedClaim>),
    Pending(PendingClaim),
}

impl From<ClaimEntry> for Value {
    fn from(entry: ClaimEntry) -> Value {
        match entry {
            ClaimEntry::Confirmed(row) => {
                let fields = Fields::new()
                    .with("id", row.id)
                    .with("title", row.title)
                    .with("owner", row.owner)
                    .with("machine", row.machine)
                    .with("agent", row.agent)
                    .with("thread", row.thread)
                    .with("generation", row.generation)
                    .with("since", row.since)
                    .with("branch", row.branch)
                    .with("state", "confirmed");
                row.activity
                    .append_to(fields)
                    .with_some("git", row.git.map(ClaimGitView::into_value))
                    .into_value()
            }
            ClaimEntry::Pending(row) => Fields::new()
                .with("id", row.id)
                .with("title", row.title)
                .with("owner", row.owner)
                .with("since", row.since)
                .with("state", row.state)
                .into_value(),
        }
    }
}

struct ClaimsResult {
    claims: Vec<Value>,
    last_sync: Value,
    git: Option<Vec<DefaultRefInfo>>,
}

impl From<ClaimsResult> for Value {
    fn from(result: ClaimsResult) -> Value {
        Fields::new()
            .with("claims", Value::Array(result.claims))
            .with("last_sync", result.last_sync)
            .with_some("git", result.git.as_deref().and_then(git_info_value))
            .into_value()
    }
}

pub(crate) fn claims(ctx: &Context<'_>, now: f64) -> Result<Reply, Failure> {
    let st = ctx.tracker_outline()?;
    let aliases = machine_aliases(&ctx.ws.settings);
    let mut entries: Vec<ClaimEntry> = Vec::new();
    for issue in st.issues_by_key() {
        let title = issue
            .read_field(Field::Title)?
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(held) = issue.claim() {
            let activity = ClaimActivity::for_owner(&st, held);
            let machine = machine_name(&aliases, &held.machine);
            let place = claim_query(issue);
            entries.push(ClaimEntry::Confirmed(Box::new(ConfirmedClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: held.owner.to_string(),
                machine: machine.to_owned(),
                agent: held.agent.as_deref().map(str::to_owned),
                thread: held.thread.as_deref().map(str::to_owned),
                generation: held.generation.clone(),
                since: held.since(),
                branch: Value::from(place.branch),
                commit: place.commit.map(str::to_owned),
                activity: activity.view(now),
                git: None,
            })));
        }
        for attempt in issue.provisional_claims() {
            entries.push(ClaimEntry::Pending(PendingClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: Value::from(&*attempt.owner),
                since: Value::from(attempt.since()),
                state: "provisional".to_owned(),
            }));
        }
        for pending in issue.unconfirmed() {
            entries.push(ClaimEntry::Pending(PendingClaim {
                id: issue.key().to_owned(),
                title: title.clone(),
                owner: Value::from(pending.by.as_str()),
                since: Value::from(pending.at()),
                state: format!("unconfirmed {}", pending.op),
            }));
        }
    }
    let git_info = attach_git_status(&ctx.ws.settings, &mut entries);
    let mut lines: Vec<Line> = Vec::with_capacity(entries.len() + 2);
    let mut rows: Vec<Value> = Vec::with_capacity(entries.len());
    for entry in entries {
        lines.push(line(&entry));
        rows.push(Value::from(entry));
    }
    let last_sync = ctx.ws.metadata(MetadataRead::Lenient)?.last_sync();
    if lines.is_empty() {
        lines.push("Nothing is claimed".into());
    }
    let shown = if last_sync.truthy() {
        str_of(&last_sync)
    } else {
        "never".to_owned()
    };
    lines.push(Line::toned(
        Tone::Dim,
        format!("(as of this machine's last sync: {shown})"),
    ));
    if let Some(bases) = &git_info
        && let Some(footer) = git_footer_line(bases)
    {
        lines.push(footer);
    }
    let result = ClaimsResult {
        claims: rows,
        last_sync,
        git: git_info,
    };
    Ok(Reply::new(result, lines).answered_from(st))
}

fn claim_query(issue: &Issue) -> ClaimQuery<'_> {
    let place = issue
        .confirmed_location()
        .unwrap_or(ClaimLocation::Unplaced);
    ClaimQuery {
        branch: place.branch(),
        commit: place.commit(),
    }
}

fn git_report(settings: &Settings, queries: &[ClaimQuery<'_>]) -> Option<ClaimStatusReport> {
    if !queries
        .iter()
        .any(|q| q.branch.is_some() || q.commit.is_some())
    {
        return None;
    }
    let default = DefaultBranch::find(settings).ok().flatten()?;
    default.claim_status_report(queries).ok()
}

fn git_view(query: ClaimQuery<'_>, status: ClaimGitStatus) -> Option<ClaimGitView> {
    let has_place = query.branch.is_some() || query.commit.is_some();
    match status {
        ClaimGitStatus::DefaultBranch => None,
        ClaimGitStatus::Unknown if !has_place => None,
        other => Some(ClaimGitView {
            status: other,
            commit: query.commit.map(str::to_owned),
        }),
    }
}

fn attach_git_status(
    settings: &beadroll_store::Settings,
    entries: &mut [ClaimEntry],
) -> Option<Vec<DefaultRefInfo>> {
    let confirmed_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| matches!(entry, ClaimEntry::Confirmed(_)).then_some(idx))
        .collect();
    let queries: Vec<ClaimQuery<'_>> = confirmed_indices
        .iter()
        .filter_map(|&idx| match entries.get(idx)? {
            ClaimEntry::Confirmed(row) => Some(ClaimQuery {
                branch: row.branch.as_str().filter(|b| !b.is_empty()),
                commit: row.commit.as_deref(),
            }),
            ClaimEntry::Pending(_) => None,
        })
        .collect();
    let report = git_report(settings, &queries)?;
    let mut reported_any = false;
    for (idx, status) in confirmed_indices.into_iter().zip(report.statuses) {
        let Some(ClaimEntry::Confirmed(row)) = entries.get_mut(idx) else {
            continue;
        };
        let query = ClaimQuery {
            branch: row.branch.as_str().filter(|b| !b.is_empty()),
            commit: row.commit.as_deref(),
        };
        if let Some(view) = git_view(query, status) {
            reported_any = true;
            row.git = Some(view);
        }
    }
    if !reported_any || report.bases.is_empty() {
        return None;
    }
    Some(report.bases)
}

fn head(text: &str) -> String {
    text.chars().take(16).collect()
}

fn line(row: &ClaimEntry) -> Line {
    match row {
        ClaimEntry::Confirmed(row) => {
            let mut out = Line::new()
                .with(Tone::Id, row.id.as_str())
                .with(Tone::Plain, "  ")
                .with(Tone::Done, format!("{:<11}", "confirmed"))
                .with(Tone::Plain, " ")
                .with(Tone::Who, row.owner.as_str())
                .with(Tone::Plain, format!("  since {}", head(&row.since)));
            out.push(
                Tone::Plain,
                format!(
                    "  gen {}  last activity {}",
                    row.generation,
                    head(&row.activity.time)
                ),
            );
            if row.branch.truthy() {
                out.push(Tone::Dim, format!("  on {}", visible(&str_of(&row.branch))));
            }
            if let Some(git) = &row.git {
                let place = if row.branch.truthy() {
                    ClaimPlace::Branched
                } else {
                    ClaimPlace::Detached
                };
                git.append_human(&mut out, place);
            }
            if let Some(idle) = &row.activity.idle_minutes
                && idle.as_i128() >= 60
            {
                out.push(
                    Tone::Dim,
                    format!("  idle {}", idle_span(idle.as_i128() as f64)),
                );
            }
            out
        }
        ClaimEntry::Pending(row) => Line::new()
            .with(Tone::Id, row.id.as_str())
            .with(Tone::Plain, "  ")
            .with(Tone::Warning, format!("{:<11}", row.state))
            .with(Tone::Plain, " ")
            .with(Tone::Who, str_of(&row.owner))
            .with(
                Tone::Plain,
                format!("  since {}", head(&str_of(&row.since))),
            ),
    }
}

#[cfg(test)]
mod tests;
