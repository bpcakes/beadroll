use std::collections::HashMap;
use std::ffi::OsString;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::query::EpicProgress;
use beadroll_core::state::{ClaimKind, Issue, State};
use beadroll_core::text::str_of;
use beadroll_git::Oid;
use beadroll_store::{current_branch, recent_commits, view_selecting};

use super::show::{ShownItem, lines_of_shown};
use super::{
    CONTEXT_FIELDS, Context, Failure, Line, Lookup, ProjectTarget, Reply, Tone, need_tracker,
    parse_fields,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GitContextMode {
    #[default]
    Include,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitContext<'a> {
    Skip,
    FromIssue,
    Commit(Option<&'a str>),
}

pub(crate) fn issue_commit(issue: &Issue) -> Option<String> {
    issue
        .where_()
        .and_then(|place| place.get("commit"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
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

pub(crate) fn context(ctx: &Context<'_>, args: &ContextArgs) -> Result<Reply, Failure> {
    let projected = parse_fields(&args.fields, CONTEXT_FIELDS)?;
    let target = args.lookup.parse(&args.id)?;
    let (st, uid) = view_selecting(ctx.ws, |outline| {
        need_tracker(outline)?;
        let uid = target.resolve(outline)?.uid();
        Ok::<_, Failure>((uid, context_uids(outline, uid)))
    })?;
    let issue = st
        .issue(uid)
        .ok_or_else(|| super::issue_not_found(uid.to_string().as_bytes()))?;
    let git = match args.git {
        GitContextMode::Include => GitContext::FromIssue,
        GitContextMode::Skip => GitContext::Skip,
    };
    let built = build_context(ctx, &st, issue, git)?;
    Ok(Reply::new(built.value, built.lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}

pub(crate) fn context_uids(st: &State, uid: EventId) -> Vec<EventId> {
    match st.issue(uid) {
        Some(issue) => st.issue_neighborhood(issue).hydration_uids(),
        None => vec![uid],
    }
}

pub(crate) fn build_context(
    ctx: &Context<'_>,
    st: &State,
    issue: &Issue,
    git_context: GitContext<'_>,
) -> Result<BuiltContext, Failure> {
    let hydrated = issue.hydrated()?;
    let neighborhood = st.issue_neighborhood(issue);
    let detail = st.detail_with(hydrated, &neighborhood.dependents);
    let shown = ShownItem::from_hydrated(detail, hydrated);
    let readiness = st.readiness();
    let mut epic_uids: Vec<EventId> = neighborhood
        .ancestors
        .iter()
        .filter(|a| a.issue_type() == "epic")
        .map(|a| a.uid())
        .collect();
    let own_epic = !st.is_done(issue) && issue.issue_type() == "epic";
    if own_epic && !epic_uids.contains(&issue.uid()) {
        epic_uids.push(issue.uid());
    }
    let epic_by_uid: HashMap<EventId, EpicProgress> = st
        .epic_progress_for(&epic_uids, &readiness)
        .into_iter()
        .map(|prog| (prog.uid, prog))
        .collect();
    let epic_remaining = (!st.is_done(issue))
        .then(|| {
            if own_epic
                && epic_by_uid
                    .get(&issue.uid())
                    .is_some_and(EpicProgress::ready_to_close)
            {
                return Some(0);
            }
            epic_by_uid
                .values()
                .filter(|prog| prog.uid != issue.uid() && !prog.closed)
                .map(EpicProgress::remaining)
                .min()
        })
        .flatten();
    let issue_leverage = st
        .leverage_with(&readiness)
        .of_with_epic_remaining(issue, epic_remaining);
    let ancestors = build_ancestors(&neighborhood.ancestors, &epic_by_uid)?;
    let predecessors = build_predecessors(&neighborhood.predecessors)?;
    let dependents = build_dependents(neighborhood.dependents_list())?;
    let siblings = build_active_siblings(&neighborhood.active_siblings);
    let git_info = match git_context {
        GitContext::Skip => None,
        GitContext::FromIssue => {
            let commit = issue_commit(issue);
            local_git_context(ctx, commit.as_deref())
        }
        GitContext::Commit(commit) => local_git_context(ctx, commit),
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

fn build_ancestors(
    chain: &[&Issue],
    epic_by_uid: &HashMap<EventId, EpicProgress>,
) -> Result<Vec<SectionRow>, Failure> {
    let mut rows = Vec::with_capacity(chain.len());
    for &ancestor in chain {
        let hydrated = ancestor.hydrated()?;
        let progress = epic_by_uid.get(&ancestor.uid()).cloned();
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
            .with("priority", ancestor.priority().number())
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

fn build_predecessors(preds: &[&Issue]) -> Result<Vec<SectionRow>, Failure> {
    let mut rows = Vec::with_capacity(preds.len());
    for &pred in preds {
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
        let (owner, branch) = match pred.claim() {
            Some(held) => (Some(held.owner.to_string()), held.branch()),
            None => (None, pred.where_branch()),
        };
        let mut provisional_owners: Vec<String> = pred
            .provisional_claims()
            .iter()
            .map(|held| held.owner.to_string())
            .collect();
        provisional_owners.sort();
        provisional_owners.dedup();
        let mut summary = format!("  {} [{}] {}", pred.key(), pred.status(), pred.title());
        if let Some(reason) = &close_reason {
            summary.push_str(&format!(" — {}", one_line(reason, 120)));
        } else if let Some(who) = &owner {
            summary.push_str(&format!(" (held by {who})"));
        } else if !provisional_owners.is_empty() {
            summary.push_str(&format!(
                " (provisional: {})",
                provisional_owners.join(", ")
            ));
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
            .with_non_empty("provisional_owners", provisional_owners)
            .with_some("branch", branch)
            .into_value();
        rows.push(SectionRow {
            line: Line::from(summary),
            value,
        });
    }
    Ok(rows)
}

fn build_dependents(dependents: &[(&Issue, &str)]) -> Result<Vec<SectionRow>, Failure> {
    let mut rows = Vec::with_capacity(dependents.len());
    for &(dep, kind) in dependents {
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
            .with("priority", dep.priority().number())
            .with("issue_type", dep.issue_type())
            .with("dependency_type", kind)
            .with_some("acceptance_criteria", ac)
            .into_value();
        rows.push(SectionRow {
            line: Line::from(text),
            value,
        });
    }
    Ok(rows)
}

fn build_active_siblings(siblings: &[&Issue]) -> Vec<SectionRow> {
    let mut rows = Vec::new();
    for &child in siblings {
        for held in child.active_holders() {
            let owner = held.owner.to_owned();
            let branch = held.branch();
            let br_text = branch
                .as_deref()
                .map(|b| format!(" on {b}"))
                .unwrap_or_default();
            let kind_note = match held.kind {
                ClaimKind::Confirmed => "",
                ClaimKind::Provisional => " (provisional)",
            };
            let line = Line::from(format!(
                "  {} {} — held by {owner}{br_text}{kind_note}",
                child.key(),
                child.title()
            ));
            let value = Fields::new()
                .with("id", child.key())
                .with("uid", child.uid().to_string())
                .with("title", child.title())
                .with("owner", owner)
                .with_some("branch", branch)
                .with_some(
                    "provisional",
                    (held.kind == ClaimKind::Provisional).then_some(Value::Bool(true)),
                )
                .into_value();
            rows.push(SectionRow { line, value });
        }
    }
    rows
}

struct GitInfo {
    lines: Vec<Line>,
    value: Value,
}

fn local_git_context(ctx: &Context<'_>, commit: Option<&str>) -> Option<GitInfo> {
    let branch = current_branch(&ctx.ws.settings);
    let commits = match commit.and_then(Oid::parse) {
        Some(commit) => recent_commits(&ctx.ws.settings, &commit, 5),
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
