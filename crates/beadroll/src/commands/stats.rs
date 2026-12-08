use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use beadroll_core::event::{DONE, Field, STATUSES};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Object, Value};
use beadroll_core::query::{Edges, EpicProgress, Readiness};
use beadroll_core::state::{Issue, State};
use beadroll_store::{MetadataRead, read_texts, view, view_outline};
use beadroll_sync::unpublished_count;

use super::{Context, Failure, Line, Lookup, Outcome, Tone, issue_not_found, need_tracker};

pub(crate) struct StatsArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) lookup: Lookup,
}

struct StatsCounts {
    total: usize,
    by_status: BTreeMap<String, usize>,
    by_priority: BTreeMap<String, usize>,
    by_type: BTreeMap<String, usize>,
    ready: usize,
    blocked: usize,
    claimed: usize,
    provisional_claims: usize,
    conflicted: usize,
    missing_acceptance: usize,
}

struct PublicationInfo {
    unpublished: Option<Int>,
    error: Option<String>,
    last_sync: Value,
}

pub(crate) fn stats(ctx: &Context<'_>, args: &StatsArgs) -> Result<Outcome, Failure> {
    let root_ref = args.lookup.parse_optional(args.root.as_deref())?;
    let mut outline = view_outline(ctx.ws)?;
    need_tracker(&outline)?;
    let (root_uid, mut scope_key, mut allowed): (
        Option<EventId>,
        Option<String>,
        Option<BTreeSet<EventId>>,
    ) = match root_ref {
        Some(target) => {
            let issue = target.resolve(&outline)?;
            let uid = issue.uid();
            let mut set = outline.descendants(uid);
            set.insert(uid);
            (Some(uid), Some(issue.key().to_owned()), Some(set))
        }
        None => (None, None, None),
    };
    let need_texts: Vec<EventId> = outline
        .issues()
        .filter(|issue| {
            allowed
                .as_ref()
                .is_none_or(|set| set.contains(&issue.uid()))
                && checks_acceptance(&outline, issue)
        })
        .map(Issue::uid)
        .collect();
    let st = if read_texts(ctx.ws, &mut outline, need_texts) {
        outline
    } else {
        let fresh = view(ctx.ws)?;
        need_tracker(&fresh)?;
        if let Some(uid) = root_uid {
            let issue = fresh
                .issue(uid)
                .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))?;
            let mut set = fresh.descendants(uid);
            set.insert(uid);
            scope_key = Some(issue.key().to_owned());
            allowed = Some(set);
        }
        fresh
    };
    let readiness = st.readiness();
    let counts = tally_stats(&st, &readiness, allowed.as_ref())?;
    let cycles = st.cycles_in(Edges::Blocking, allowed.as_ref()).len();
    let epics = st.epic_progress(&readiness, allowed.as_ref());
    let (unpublished, error) = match unpublished_count(ctx.ws) {
        Ok(counted) => (counted, None),
        Err(err) => (None, Some(err.to_string())),
    };
    let last_sync = ctx
        .ws
        .metadata(MetadataRead::Lenient)
        .ok()
        .and_then(|meta| meta.value("last_sync").cloned())
        .unwrap_or(Value::Null);
    let pub_info = PublicationInfo {
        unpublished,
        error,
        last_sync,
    };
    let lines = render_stats(
        scope_key.as_deref(),
        &counts,
        cycles,
        &epics,
        &pub_info,
        st.integrity().len(),
    );
    let result = build_json(
        scope_key,
        &counts,
        cycles,
        epics,
        pub_info,
        st.integrity().len(),
    );
    Ok(Outcome::new(result, lines).answered_from(st).settled())
}

fn tally_stats(
    st: &State,
    readiness: &Readiness<'_>,
    allowed: Option<&BTreeSet<EventId>>,
) -> Result<StatsCounts, Failure> {
    let mut by_status: BTreeMap<String, usize> =
        STATUSES.iter().map(|s| ((*s).to_owned(), 0)).collect();
    let mut by_priority: BTreeMap<String, usize> = (0..=4).map(|p| (format!("P{p}"), 0)).collect();
    let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0usize;
    let mut ready = 0usize;
    let mut blocked = 0usize;
    let mut claimed = 0usize;
    let mut provisional_claims = 0usize;
    let mut conflicted = 0usize;
    let mut missing_acceptance = 0usize;
    for issue in st.issues() {
        if allowed.is_some_and(|set| !set.contains(&issue.uid())) {
            continue;
        }
        total += 1;
        *by_status.entry(issue.status().to_owned()).or_default() += 1;
        *by_type.entry(issue.issue_type().to_owned()).or_default() += 1;
        if !st.is_done(issue) {
            *by_priority
                .entry(format!("P{}", issue.priority()))
                .or_default() += 1;
            if st.is_ready(readiness, issue) {
                ready += 1;
            } else if readiness.is_blocked(issue) {
                blocked += 1;
            }
            if issue.claim().is_some() {
                claimed += 1;
            }
            provisional_claims += issue.provisional_claims().len();
            if missing_ac(st, issue)? {
                missing_acceptance += 1;
            }
        }
        if !st.disputed_fields(issue).is_empty() {
            conflicted += 1;
        }
    }
    Ok(StatsCounts {
        total,
        by_status,
        by_priority,
        by_type,
        ready,
        blocked,
        claimed,
        provisional_claims,
        conflicted,
        missing_acceptance,
    })
}

fn checks_acceptance(st: &State, issue: &Issue) -> bool {
    !st.is_done(issue)
        && !DONE.contains(&issue.status())
        && matches!(issue.issue_type(), "task" | "bug" | "feature")
}

fn missing_ac(st: &State, issue: &Issue) -> Result<bool, Failure> {
    if !checks_acceptance(st, issue) {
        return Ok(false);
    }
    let hydrated = issue.hydrated()?;
    Ok(!hydrated
        .get(Field::AcceptanceCriteria)
        .is_some_and(Value::truthy))
}

fn count_object(map: &BTreeMap<String, usize>) -> Object {
    map.iter()
        .map(|(k, v)| (k.clone(), Value::from(*v as i64)))
        .collect()
}

fn build_json(
    scope: Option<String>,
    counts: &StatsCounts,
    cycles: usize,
    epics: Vec<EpicProgress>,
    pub_info: PublicationInfo,
    integrity: usize,
) -> Value {
    Fields::new()
        .with_some("scope", scope)
        .with("total", counts.total as i64)
        .with("ready", counts.ready as i64)
        .with("blocked", counts.blocked as i64)
        .with("claimed", counts.claimed as i64)
        .with("provisional_claims", counts.provisional_claims as i64)
        .with("conflicted", counts.conflicted as i64)
        .with("cycles", cycles as i64)
        .with(
            "missing_acceptance_criteria",
            counts.missing_acceptance as i64,
        )
        .with("integrity", integrity as i64)
        .with(
            "unpublished",
            pub_info.unpublished.map_or(Value::Null, Value::Int),
        )
        .with_some("unpublished_error", pub_info.error)
        .with("last_sync", pub_info.last_sync)
        .with("by_status", count_object(&counts.by_status))
        .with("by_priority_open", count_object(&counts.by_priority))
        .with("by_type", count_object(&counts.by_type))
        .with("epics", epics)
        .into_value()
}

fn render_stats(
    scope: Option<&str>,
    counts: &StatsCounts,
    cycles: usize,
    epics: &[EpicProgress],
    pub_info: &PublicationInfo,
    integrity: usize,
) -> Vec<Line> {
    let heading = match scope {
        Some(id) => format!("Stats for {id}: {} total", counts.total),
        None => format!("Tracker stats: {} total", counts.total),
    };
    let mut lines = vec![
        Line::toned(Tone::Strong, heading),
        Line::from(format!(
            "  actionable: {} ready · {} claimed · {} blocked",
            counts.ready, counts.claimed, counts.blocked
        )),
    ];
    let statuses: Vec<String> = counts
        .by_status
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    if !statuses.is_empty() {
        lines.push(Line::from(format!(
            "  status:     {}",
            statuses.join(" · ")
        )));
    }
    let prios: Vec<String> = counts
        .by_priority
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    if !prios.is_empty() {
        lines.push(Line::from(format!("  open prio:  {}", prios.join(" · "))));
    }
    let mut health = Vec::new();
    if counts.conflicted > 0 {
        health.push(format!("{} conflicted", counts.conflicted));
    }
    if cycles > 0 {
        health.push(format!("{cycles} blocking cycle(s)"));
    }
    if counts.missing_acceptance > 0 {
        health.push(format!("{} missing acceptance", counts.missing_acceptance));
    }
    if counts.provisional_claims > 0 {
        health.push(format!(
            "{} provisional claim(s)",
            counts.provisional_claims
        ));
    }
    if integrity > 0 {
        health.push(format!("{integrity} integrity problem(s)"));
    }
    if let Some(behind) = pub_info.unpublished.as_ref().filter(|n| **n > Int::from(0)) {
        health.push(format!("{behind} unpublished event(s)"));
    } else if let Some(problem) = pub_info.error.as_deref() {
        health.push(format!("unpublished count unavailable ({problem})"));
    }
    if !health.is_empty() {
        lines.push(Line::toned(
            Tone::Warning,
            format!("  attention:  {}", health.join(" · ")),
        ));
    }
    for epic in epics {
        lines.push(Line::from(format!(
            "  epic {} [P{}] {}/{} done ({} ready, {} held) — {}",
            epic.id, epic.priority, epic.done, epic.total, epic.ready, epic.held, epic.title
        )));
    }
    lines
}
