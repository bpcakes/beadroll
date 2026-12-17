mod elsewhere;
mod landed;
mod render;

use std::collections::{BTreeSet, HashSet};

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Int, Value};
use beadroll_core::query::{Edges, EpicProgress, SortOrder};
use beadroll_core::recap::encode_cursor;
use beadroll_core::state::{ClaimLocation, Issue, State, WorkTip};
use beadroll_core::text::{repr, str_of};
use beadroll_core::view::Brief;
use beadroll_git::redact_urls_in_text;
use beadroll_store::{
    Actor, DefaultBranch, Holder, Label, MetadataRead, OtherThreads, Workspace, current_branch,
    machine_aliases, projection_selecting,
};
use beadroll_sync::unpublished_count_strict;

use self::elsewhere::{Elsewhere, held_elsewhere};
use self::landed::{
    LandedIndex, MergedEntry, detect_standing_landed, examined_candidates, issue_matches_branch,
    select_merged_entries,
};
pub(crate) use self::render::{
    Anomalies, BranchMatch, ElsewhereClaim, MergedIssue, PeerClaim, ReadyPreview,
};
use self::render::{StandingLines, TrackerLine, build_lines, tracker_line};
use crate::commands::{
    ClaimActivity, ExcludePolicy, Failure, machine_name, need_tracker, partition_excluded,
};

const TOP_READY: usize = 3;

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
    pub(crate) ready_excluded_count: Option<usize>,
    pub(crate) ready_exclude_labels: Option<Vec<String>>,
    pub(crate) unpublished: Option<Int>,
    pub(crate) unpublished_error: Option<String>,
    pub(crate) last_sync: Value,
    pub(crate) cursor: String,
    pub(crate) anomalies: Anomalies,
    pub(crate) epics: Vec<EpicProgress>,
    pub(crate) top_ready: Vec<ReadyPreview>,
    pub(crate) state: State,
}

pub(crate) fn standing(
    ws: &Workspace,
    reader: &Reader<'_>,
    exclude_policy: ExcludePolicy,
) -> Result<Standing, Failure> {
    let others = (reader.replica).and_then(|replica| reader.actor.other_threads(replica));
    let (view, ()) = projection_selecting(ws, |st| {
        need_tracker(st)?;
        Ok::<_, Failure>(((), Vec::new()))
    })?;
    let cursor = encode_cursor(&view.placed_heads);
    let waiting_attempts = view.pending_attempts;
    let st = view.state;
    let default_branch = DefaultBranch::find(&ws.settings).ok().flatten();
    let readiness = st.readiness();
    let leverage = st.leverage_with(&readiness);
    let partition = partition_ready(ws, &st, &readiness, exclude_policy);
    let mut ready_issues = partition.issues;
    let excluded_uids = partition.excluded;
    let excluded_count = excluded_uids.len();
    let ready_count = ready_issues.len();
    let ready_excluded_count = partition.reported_count;
    let ready_exclude_labels = partition.reported_labels;
    let metrics = leverage.sort_with_metrics(&mut ready_issues, SortOrder::Leverage);
    let top_ready_issues: &[&Issue] = &ready_issues[..ready_issues.len().min(TOP_READY)];
    let peer_issues = peer_claim_issues(&st, reader.me, others.as_ref());
    let (elsewhere, merged, landed) = resolve_standing_landed(
        &st,
        reader.me,
        others.as_ref(),
        &peer_issues,
        top_ready_issues,
        default_branch.as_ref(),
    );
    let branch_now = current_branch(&ws.settings);
    let branch_matches = matching_branch(&st, branch_now.as_deref(), default_branch.as_ref());
    let aliases = machine_aliases(&ws.settings);
    let active_peers = peer_claims(&st, &peer_issues, &landed, &aliases, reader.now);
    let top_ready: Vec<ReadyPreview> = top_ready_issues
        .iter()
        .map(|issue| ReadyPreview {
            brief: st.brief(issue),
            leverage: metrics
                .get(&issue.uid())
                .cloned()
                .unwrap_or_else(|| leverage.of(issue)),
            landed: issue
                .released_work_tip_since_created()
                .and_then(|tip| landed.of(tip))
                .is_some(),
        })
        .collect();
    let epics: Vec<EpicProgress> = leverage.epics_excluding(&excluded_uids);
    let anomalies = collect_anomalies(&st, waiting_attempts);
    let summary = tracker_summary(
        ws,
        &st,
        reader.me,
        ready_count,
        excluded_count,
        waiting_attempts,
    );
    let lines = build_lines(&StandingLines {
        summary_line: summary.line,
        branch_now: branch_now.as_deref(),
        branch_matches: &branch_matches,
        others: others.as_ref(),
        elsewhere: &elsewhere,
        active_peers: &active_peers,
        merged: &merged,
        anomalies: &anomalies,
        epics: &epics,
        top_ready_issues,
        top_ready: &top_ready,
        now: reader.now,
    });
    let elsewhere = (elsewhere.iter())
        .map(|held| held.to_claim(reader.now))
        .collect();
    let merged = merged.iter().map(merged_issue).collect();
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
        ready_excluded_count,
        ready_exclude_labels,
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

struct ReadyPartition<'s> {
    issues: Vec<&'s Issue>,
    excluded: HashSet<EventId>,
    reported_count: Option<usize>,
    reported_labels: Option<Vec<String>>,
}

fn partition_ready<'s>(
    ws: &Workspace,
    st: &'s State,
    readiness: &beadroll_core::query::Readiness<'_>,
    exclude_policy: ExcludePolicy,
) -> ReadyPartition<'s> {
    let configured = ws.config.ready_exclude_labels();
    let (issues, excluded) = partition_excluded(
        st.issues().filter(|i| st.is_ready(readiness, i)),
        &configured,
        exclude_policy,
    );
    let (reported_count, reported_labels) = if configured.is_empty() {
        (None, None)
    } else {
        let active = if exclude_policy == ExcludePolicy::ApplyConfig {
            configured.iter().map(|label| (*label).to_owned()).collect()
        } else {
            Vec::new()
        };
        (Some(excluded.len()), Some(active))
    };
    ReadyPartition {
        issues,
        excluded,
        reported_count,
        reported_labels,
    }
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
    ready_excluded: usize,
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
        ready_excluded,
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
        .filter(|i| issue_matches_branch(i, branch))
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
    landed: &LandedIndex,
    aliases: &std::collections::BTreeMap<String, String>,
    now: f64,
) -> Vec<PeerClaim> {
    let mut peers = Vec::new();
    for &issue in peer_issues {
        let Some(held) = issue.claim() else {
            continue;
        };
        let branch = issue
            .confirmed_location()
            .and_then(ClaimLocation::branch)
            .map(str::to_owned);
        let entry = issue
            .confirmed_work_tip_since_created()
            .and_then(|tip| landed.of(tip));
        peers.push(PeerClaim {
            id: issue.key().to_owned(),
            title: issue.title().to_owned(),
            owner: held.owner.to_string(),
            machine: machine_name(aliases, &held.machine).to_owned(),
            branch,
            activity: ClaimActivity::for_owner(st, held).view(now),
            merged: entry.is_some(),
            merge_commit: entry.and_then(|info| info.merge_commit),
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

fn resolve_standing_landed<'s>(
    st: &'s State,
    me: &Label,
    others: Option<&OtherThreads>,
    peer_issues: &[&'s Issue],
    top_ready_issues: &[&'s Issue],
    default_branch: Option<&DefaultBranch>,
) -> (Vec<Elsewhere<'s>>, Vec<MergedEntry<'s>>, LandedIndex) {
    let examined = examined_candidates(st, me, others);
    let mut elsewhere = match others {
        Some(others) => held_elsewhere(st, others),
        None => Vec::new(),
    };
    let elsewhere_tips: Vec<WorkTip<'_>> = elsewhere
        .iter()
        .filter_map(Elsewhere::work_tip_since_created)
        .collect();
    let landed = detect_standing_landed(
        &examined,
        &elsewhere_tips,
        peer_issues,
        top_ready_issues,
        default_branch,
    );
    for held in &mut elsewhere {
        held.landed = held.work_tip_since_created().and_then(|tip| landed.of(tip));
    }
    let merged = select_merged_entries(
        &examined,
        |uid| {
            elsewhere
                .iter()
                .find(|held| held.issue.uid() == uid && held.is_merged())
                .map(|held| held.claim_id)
        },
        &landed,
    );
    (elsewhere, merged, landed)
}

fn merged_issue(entry: &MergedEntry<'_>) -> MergedIssue {
    MergedIssue {
        id: entry.issue.key().to_owned(),
        branch: entry.tip.branch.clone(),
        commit: Some(entry.tip.commit.clone()),
        merge_commit: entry.tip.merge_commit.clone(),
    }
}
