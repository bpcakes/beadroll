use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use beadroll_core::event::STATUSES;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Object, Value};
use beadroll_core::query::{Edges, EpicProgress, Readiness, Subtree};
use beadroll_core::state::State;
use beadroll_store::{MetadataRead, view_selecting};
use beadroll_sync::unpublished_count_strict;

use super::select::{acceptance_candidates, lacks_acceptance};
use super::{Context, Failure, Line, Lookup, Reply, Tone, need_tracker};

pub(crate) struct StatsArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) lookup: Lookup,
}

#[derive(Default)]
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
    cycles: usize,
}

struct PublicationInfo {
    unpublished: Option<Int>,
    error: Option<String>,
    last_sync: Value,
}

pub(crate) fn stats(ctx: &Context<'_>, args: &StatsArgs) -> Result<Reply, Failure> {
    let root_ref = args.lookup.parse_optional(args.root.as_deref())?;
    let (st, (scope_key, allowed)) = view_selecting(ctx.ws, |outline| {
        need_tracker(outline)?;
        let (scope_key, allowed): (Option<String>, Option<BTreeSet<EventId>>) = match &root_ref {
            Some(target) => {
                let issue = target.resolve(outline)?;
                let set = outline.subtree(issue.uid(), Subtree::IncludingRoot);
                (Some(issue.key().to_owned()), Some(set))
            }
            None => (None, None),
        };
        let need_texts = acceptance_candidates(outline, allowed.as_ref());
        Ok::<_, Failure>(((scope_key, allowed), need_texts))
    })?;
    let readiness = st.readiness();
    let counts = tally_stats(&st, &readiness, allowed.as_ref())?;
    let epics = st.epic_progress(&readiness, allowed.as_ref());
    let (unpublished, error) = match unpublished_count_strict(ctx.ws) {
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
        &epics,
        &pub_info,
        st.integrity().len(),
    );
    let result = build_json(scope_key, counts, epics, pub_info, st.integrity().len());
    Ok(Reply::new(result, lines).answered_from(st).settled())
}

fn tally_stats(
    st: &State,
    readiness: &Readiness<'_>,
    allowed: Option<&BTreeSet<EventId>>,
) -> Result<StatsCounts, Failure> {
    let mut counts = StatsCounts {
        by_status: STATUSES.iter().map(|s| ((*s).to_owned(), 0)).collect(),
        by_priority: (0..=4).map(|p| (format!("P{p}"), 0)).collect(),
        ..StatsCounts::default()
    };
    let mut active = BTreeSet::new();
    for issue in st.issues() {
        if allowed.is_some_and(|set| !set.contains(&issue.uid())) {
            continue;
        }
        counts.total += 1;
        *counts
            .by_status
            .entry(issue.status().to_owned())
            .or_default() += 1;
        *counts
            .by_type
            .entry(issue.issue_type().to_owned())
            .or_default() += 1;
        if !st.is_done(issue) {
            active.insert(issue.uid());
            *counts
                .by_priority
                .entry(format!("P{}", issue.priority()))
                .or_default() += 1;
            if st.is_ready(readiness, issue) {
                counts.ready += 1;
            } else if readiness.is_blocked(issue) {
                counts.blocked += 1;
            }
            if issue.claim().is_some() {
                counts.claimed += 1;
            }
            counts.provisional_claims += issue.provisional_claims().len();
            if st.needs_acceptance_criteria(issue) && lacks_acceptance(issue.hydrated()?) {
                counts.missing_acceptance += 1;
            }
        }
        if !st.disputed_fields(issue).is_empty() {
            counts.conflicted += 1;
        }
    }
    counts.cycles = st.cycles_in(Edges::WaitsFor, Some(&active)).len();
    Ok(counts)
}

fn count_object(map: BTreeMap<String, usize>) -> Object {
    map.into_iter()
        .map(|(k, v)| (k, Value::from(v as i64)))
        .collect()
}

fn build_json(
    scope: Option<String>,
    counts: StatsCounts,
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
        .with("cycles", counts.cycles as i64)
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
        .with("by_status", count_object(counts.by_status))
        .with("by_priority_open", count_object(counts.by_priority))
        .with("by_type", count_object(counts.by_type))
        .with("epics", epics)
        .into_value()
}

fn render_stats(
    scope: Option<&str>,
    counts: &StatsCounts,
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
    for (heading, values) in [
        ("  status:     ", &counts.by_status),
        ("  open prio:  ", &counts.by_priority),
    ] {
        let entries: Vec<String> = values
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(k, n)| format!("{k} {n}"))
            .collect();
        if !entries.is_empty() {
            lines.push(Line::from(format!("{heading}{}", entries.join(" · "))));
        }
    }
    let mut health = Vec::new();
    for (count, label) in [
        (counts.conflicted, "conflicted"),
        (counts.cycles, "dependency cycle(s)"),
        (counts.missing_acceptance, "missing acceptance"),
        (counts.provisional_claims, "provisional claim(s)"),
        (integrity, "integrity problem(s)"),
    ] {
        if count > 0 {
            health.push(format!("{count} {label}"));
        }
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
