use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

use beadroll_core::event::{Field, PARENT_CHILD};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::query::{EpicProgress, blocking};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_store::{current_branch, recent_commits, view_outline};

use super::show::{ShownItem, lines_of_shown};
use super::{Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, parse_fields, texts_in};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GitContextMode {
    #[default]
    Include,
    Skip,
}

pub(crate) struct ContextArgs {
    pub(crate) id: OsString,
    pub(crate) git: GitContextMode,
    pub(crate) fields: Vec<OsString>,
    pub(crate) lookup: Lookup,
}

pub(crate) struct BuiltContext {
    pub(crate) value: Value,
    pub(crate) lines: Vec<Line>,
}

pub(crate) fn context(ctx: &Context<'_>, args: &ContextArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.fields)?;
    let target = args.lookup.parse(&args.id)?;
    let outline = view_outline(ctx.ws)?;
    need_tracker(&outline)?;
    let uid = target.resolve(&outline)?.uid();
    let needed = context_uids(&outline, uid);
    let st = texts_in(ctx.ws, outline, needed)?;
    let issue = st
        .issue(uid)
        .ok_or_else(|| super::issue_not_found(uid.to_string().as_bytes()))?;
    let built = build_context(ctx, &st, issue, args.git)?;
    Ok(Outcome::new(built.value, built.lines)
        .projected(projected)
        .answered_from(st))
}

pub(crate) fn context_uids(st: &State, uid: EventId) -> Vec<EventId> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |id: EventId| {
        if seen.insert(id) {
            ids.push(id);
        }
    };
    add(uid);
    let Some(issue) = st.issue(uid) else {
        return ids;
    };
    for ancestor in ancestor_chain(st, issue) {
        add(ancestor.uid());
    }
    for edge in issue.deps().keys().filter(|e| blocking(e.kind())) {
        if let Some(pred) = st.target(edge.to()) {
            add(pred.uid());
        }
    }
    for blocker in st.blocker_lists_for(&[issue]).of(issue) {
        add(blocker.uid());
    }
    let dependents = st.dependents_of([issue]);
    for (dep, _) in dependents.of(issue).unwrap_or_default() {
        add(dep.uid());
    }
    ids
}

pub(crate) fn build_context(
    ctx: &Context<'_>,
    st: &State,
    issue: &Issue,
    git_mode: GitContextMode,
) -> Result<BuiltContext, Failure> {
    let hydrated = issue.hydrated()?;
    let detail = st.detail(hydrated);
    let shown = ShownItem::from_hydrated(detail, hydrated);
    let leverage = st.leverage();
    let issue_leverage = leverage.of(issue);
    let readiness = leverage.readiness();
    let ancestors = build_ancestors(st, issue, readiness, leverage.epics())?;
    let predecessors = build_predecessors(st, issue)?;
    let dependents = build_dependents(st, issue)?;
    let siblings = build_active_siblings(st, issue);
    let git_info = if git_mode == GitContextMode::Include {
        local_git_context(ctx, issue)
    } else {
        None
    };
    let mut lines = lines_of_shown(&shown);
    append_context_lines(
        &mut lines,
        &ancestors,
        &predecessors,
        &dependents,
        &siblings,
        git_info.as_ref(),
    );
    let value = Fields::new()
        .with("issue", shown.into_value())
        .with("leverage", Value::from(&issue_leverage))
        .with_non_empty(
            "ancestors",
            ancestors.into_iter().map(|a| a.value).collect::<Vec<_>>(),
        )
        .with_non_empty(
            "predecessors",
            predecessors
                .into_iter()
                .map(|p| p.value)
                .collect::<Vec<_>>(),
        )
        .with_non_empty(
            "dependents",
            dependents.into_iter().map(|d| d.value).collect::<Vec<_>>(),
        )
        .with_non_empty(
            "active_siblings",
            siblings.into_iter().map(|s| s.value).collect::<Vec<_>>(),
        )
        .with_some("git", git_info.map(|g| g.value))
        .into_value();
    Ok(BuiltContext { value, lines })
}

struct SectionRow {
    line: Line,
    value: Value,
}

fn ancestor_chain<'s>(st: &'s State, start: &'s Issue) -> Vec<&'s Issue> {
    let mut out = Vec::new();
    let mut seen = HashSet::from([start.uid()]);
    let mut queue = st.parents_of(start);
    while let Some(parent) = queue.pop() {
        if !seen.insert(parent.uid()) {
            continue;
        }
        out.push(parent);
        queue.extend(st.parents_of(parent));
    }
    out
}

fn build_ancestors(
    st: &State,
    issue: &Issue,
    readiness: &beadroll_core::query::Readiness<'_>,
    open_epics: &[EpicProgress],
) -> Result<Vec<SectionRow>, Failure> {
    let chain = ancestor_chain(st, issue);
    let open_by_uid: HashMap<EventId, &EpicProgress> =
        open_epics.iter().map(|epic| (epic.uid, epic)).collect();
    let extra_uids: Vec<EventId> = chain
        .iter()
        .filter(|a| a.issue_type() == "epic" && !open_by_uid.contains_key(&a.uid()))
        .map(|a| a.uid())
        .collect();
    let extra_by_uid: HashMap<EventId, EpicProgress> = if extra_uids.len() == 1 {
        st.epic_progress_of(extra_uids[0], readiness)
            .map(|prog| (prog.uid, prog))
            .into_iter()
            .collect()
    } else if extra_uids.len() > 1 {
        st.epic_progress_for(&extra_uids, readiness)
            .into_iter()
            .map(|prog| (prog.uid, prog))
            .collect()
    } else {
        HashMap::new()
    };
    let mut rows = Vec::new();
    for ancestor in chain {
        let hydrated = ancestor.hydrated()?;
        let progress = (ancestor.issue_type() == "epic")
            .then(|| {
                open_by_uid
                    .get(&ancestor.uid())
                    .copied()
                    .or_else(|| extra_by_uid.get(&ancestor.uid()))
                    .cloned()
            })
            .flatten();
        let design = hydrated
            .get(Field::Design)
            .filter(|v| v.truthy())
            .map(str_of);
        let acceptance = hydrated
            .get(Field::AcceptanceCriteria)
            .filter(|v| v.truthy())
            .map(str_of);
        let prog_text = progress
            .as_ref()
            .map(|p| format!(" [{}/{} done]", p.done, p.total))
            .unwrap_or_default();
        let mut text = format!(
            "  {} [{}] {}{prog_text}",
            ancestor.key(),
            ancestor.issue_type(),
            ancestor.title()
        );
        if let Some(d) = &design {
            text.push_str(&format!(" · design: {}", one_line(d, 100)));
        }
        if let Some(a) = &acceptance {
            text.push_str(&format!(" · ac: {}", one_line(a, 100)));
        }
        let value = Fields::new()
            .with("id", ancestor.key())
            .with("uid", ancestor.uid().to_string())
            .with("title", ancestor.title())
            .with("status", ancestor.status())
            .with("issue_type", ancestor.issue_type())
            .with("priority", ancestor.priority().to_value())
            .with_some("design", design)
            .with_some("acceptance_criteria", acceptance)
            .with_some("progress", progress)
            .into_value();
        rows.push(SectionRow {
            line: Line::from(text),
            value,
        });
    }
    Ok(rows)
}

fn build_predecessors(st: &State, issue: &Issue) -> Result<Vec<SectionRow>, Failure> {
    let mut preds: Vec<&Issue> = issue
        .deps()
        .keys()
        .filter(|e| blocking(e.kind()))
        .filter_map(|e| st.target(e.to()))
        .collect();
    preds.extend(st.blocker_lists_for(&[issue]).of(issue));
    preds.sort_by(|a, b| a.key().cmp(b.key()));
    preds.dedup_by_key(|i| i.uid());
    let mut rows = Vec::new();
    for pred in preds {
        let hydrated = pred.hydrated()?;
        let close_reason = hydrated
            .get(Field::CloseReason)
            .filter(|v| v.truthy())
            .map(str_of);
        let closed_on = pred.closed_on().filter(|v| v.truthy()).cloned();
        let last_comment = hydrated
            .comments()
            .last()
            .and_then(|c| c.get("text"))
            .filter(|v| v.truthy())
            .map(|v| str_of(&v));
        let owner = pred.claim().map(|c| c.owner.to_string());
        let branch = pred
            .where_()
            .and_then(|p| p.get("branch"))
            .filter(|b| b.truthy())
            .map(str_of);
        let mut summary = format!("  {} [{}] {}", pred.key(), pred.status(), pred.title());
        if let Some(reason) = &close_reason {
            summary.push_str(&format!(" — {}", one_line(reason, 120)));
        } else if let Some(who) = &owner {
            summary.push_str(&format!(" (held by {who})"));
        }
        if let Some(comment) = &last_comment {
            summary.push_str(&format!(" · last note: {}", one_line(comment, 100)));
        }
        let value = Fields::new()
            .with("id", pred.key())
            .with("uid", pred.uid().to_string())
            .with("title", pred.title())
            .with("status", pred.status())
            .with_some("close_reason", close_reason)
            .with_some("closed_on", closed_on)
            .with_some("last_comment", last_comment)
            .with_some("claim_owner", owner)
            .with_some("branch", branch)
            .into_value();
        rows.push(SectionRow {
            line: Line::from(summary),
            value,
        });
    }
    Ok(rows)
}

fn build_dependents(st: &State, issue: &Issue) -> Result<Vec<SectionRow>, Failure> {
    let dependents = st.dependents_of([issue]);
    let mut rows = Vec::new();
    for (dep, kind) in dependents.of(issue).unwrap_or_default() {
        let hydrated = dep.hydrated()?;
        let ac = hydrated
            .get(Field::AcceptanceCriteria)
            .filter(|v| v.truthy())
            .map(str_of);
        let mut text = format!(
            "  {} ({kind}) [{}] {}",
            dep.key(),
            dep.status(),
            dep.title()
        );
        if let Some(a) = &ac {
            text.push_str(&format!(" · ac: {}", one_line(a, 100)));
        }
        let value = Fields::new()
            .with("id", dep.key())
            .with("uid", dep.uid().to_string())
            .with("title", dep.title())
            .with("status", dep.status())
            .with("priority", dep.priority().to_value())
            .with("issue_type", dep.issue_type())
            .with("dependency_type", *kind)
            .with_some("acceptance_criteria", ac)
            .into_value();
        rows.push(SectionRow {
            line: Line::from(text),
            value,
        });
    }
    Ok(rows)
}

fn build_active_siblings(st: &State, issue: &Issue) -> Vec<SectionRow> {
    let mut seen = HashSet::from([issue.uid()]);
    let mut siblings = Vec::new();
    for parent in st.parents_of(issue) {
        for &child_uid in st.children(parent.uid()) {
            if !seen.insert(child_uid) {
                continue;
            }
            let Some(child) = st.issue(child_uid) else {
                continue;
            };
            if st.is_done(child) {
                continue;
            }
            let has_parent = child
                .deps()
                .keys()
                .any(|e| e.kind() == PARENT_CHILD && e.to().id() == Some(parent.uid()));
            if !has_parent {
                continue;
            }
            if let Some(held) = child.claim() {
                siblings.push((child, held.owner.to_string(), held.where_.clone()));
            }
        }
    }
    siblings.sort_by(|a, b| a.0.key().cmp(b.0.key()));
    siblings
        .into_iter()
        .map(|(child, owner, place)| {
            let branch = place
                .as_deref()
                .and_then(|p| p.get("branch"))
                .filter(|b| b.truthy())
                .map(str_of);
            let br_text = branch
                .as_deref()
                .map(|b| format!(" on {b}"))
                .unwrap_or_default();
            let line = Line::from(format!(
                "  {} {} — held by {owner}{br_text}",
                child.key(),
                child.title()
            ));
            let value = Fields::new()
                .with("id", child.key())
                .with("uid", child.uid().to_string())
                .with("title", child.title())
                .with("owner", owner)
                .with_some("branch", branch)
                .into_value();
            SectionRow { line, value }
        })
        .collect()
}

struct GitInfo {
    lines: Vec<Line>,
    value: Value,
}

fn local_git_context(ctx: &Context<'_>, issue: &Issue) -> Option<GitInfo> {
    let branch = current_branch(&ctx.ws.settings);
    let commit = issue
        .where_()
        .and_then(|place| place.get("commit"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let commits = match commit {
        Some(commit) => recent_commits(&ctx.ws.settings, commit, 5),
        None => Vec::new(),
    };
    if branch.is_none() && commits.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    if let Some(b) = &branch {
        lines.push(Line::toned(Tone::Dim, format!("  current branch: {b}")));
    }
    for commit in &commits {
        lines.push(Line::toned(Tone::Dim, format!("  commit: {commit}")));
    }
    let value = Fields::new()
        .with_some("current_branch", branch)
        .with_non_empty("recent_commits", commits)
        .into_value();
    Some(GitInfo { lines, value })
}

fn append_context_lines(
    lines: &mut Vec<Line>,
    ancestors: &[SectionRow],
    predecessors: &[SectionRow],
    dependents: &[SectionRow],
    siblings: &[SectionRow],
    git_info: Option<&GitInfo>,
) {
    let sections: [(&str, &[SectionRow]); 4] = [
        ("Ancestors", ancestors),
        ("Predecessors", predecessors),
        ("Dependents", dependents),
        ("Active siblings", siblings),
    ];
    for (title, rows) in sections {
        if rows.is_empty() {
            continue;
        }
        lines.push(Line::toned(Tone::Heading, format!("{title}:")));
        lines.extend(rows.iter().map(|r| r.line.clone()));
    }
    if let Some(git) = git_info {
        lines.push(Line::toned(Tone::Heading, "Git:"));
        lines.extend(git.lines.iter().cloned());
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        collapsed
    } else {
        let cut: String = collapsed.chars().take(limit.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}
