use std::collections::HashSet;
use std::ffi::OsString;

use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
pub(crate) use beadroll_core::query::TreeScope;
use beadroll_core::query::{NodeMarker, TreeEntry, TreePosition};
use beadroll_core::state::State;
use beadroll_core::view::icon;
use beadroll_store::view_outline;

use super::{
    Context, Failure, Line, Lookup, Outcome, OutputMode, ProjectTarget, TREE_FIELDS, Tone,
    need_tracker, parse_fields,
};

pub(crate) struct TreeArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) scope: TreeScope,
    pub(crate) depth: Option<Int>,
    pub(crate) fields: Vec<OsString>,
    pub(crate) lookup: Lookup,
}

struct TreeNode {
    id: String,
    uid: EventId,
    title: String,
    status: String,
    priority: Value,
    issue_type: String,
    depth: usize,
    parent: Option<String>,
    blocked: bool,
    blocked_by: Vec<String>,
    claim_owner: Option<String>,
    provisional_owners: Vec<String>,
    branch: Option<String>,
    children_done: usize,
    children_total: usize,
    marker: NodeMarker,
}

impl From<TreeNode> for Value {
    fn from(node: TreeNode) -> Value {
        Fields::new()
            .with("id", node.id)
            .with("uid", node.uid.to_string())
            .with("title", node.title)
            .with("status", node.status)
            .with("priority", node.priority)
            .with("issue_type", node.issue_type)
            .with("depth", node.depth as i64)
            .with_some("parent", node.parent)
            .with("blocked", node.blocked)
            .with_non_empty("blocked_by", node.blocked_by)
            .with_some("claim_owner", node.claim_owner)
            .with_non_empty("provisional_owners", node.provisional_owners)
            .with_some("branch", node.branch)
            .with_some(
                "children_done",
                (node.children_total > 0).then_some(Value::from(node.children_done as i64)),
            )
            .with_some(
                "children_total",
                (node.children_total > 0).then_some(Value::from(node.children_total as i64)),
            )
            .with_some(
                "cycle",
                (node.marker == NodeMarker::Cycle).then_some(Value::Bool(true)),
            )
            .with_some(
                "shared",
                (node.marker == NodeMarker::Shared).then_some(Value::Bool(true)),
            )
            .into_value()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guide {
    Blank,
    Vertical,
}

pub(crate) fn tree(ctx: &Context<'_>, args: &TreeArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.fields, TREE_FIELDS)?;
    let max_depth = args
        .depth
        .as_ref()
        .map(|n| usize::try_from(n.as_i128()).unwrap_or(usize::MAX));
    let root_ref = args.lookup.parse_optional(args.root.as_deref())?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let root_uid = match root_ref {
        Some(target) => Some(target.resolve(&st)?.uid()),
        None => None,
    };
    let hierarchy = st.hierarchy_tree(root_uid, args.scope, max_depth);
    let root_ids: Vec<String> = hierarchy
        .roots
        .iter()
        .map(|issue| issue.key().to_owned())
        .collect();
    let (nodes, mut lines) = format_entries(&st, &hierarchy.entries, ctx.output);
    if ctx.output == OutputMode::Human && lines.is_empty() {
        lines.push("No issues".into());
    }
    let result = Fields::new()
        .with("roots", root_ids)
        .with("nodes", Value::Array(nodes))
        .into_value();
    Ok(Outcome::new(result, lines)
        .projected(projected, ProjectTarget::ArrayKey("nodes"))
        .answered_from(st))
}

fn format_entries(
    st: &State,
    entries: &[TreeEntry<'_>],
    output: OutputMode,
) -> (Vec<Value>, Vec<Line>) {
    let mut nodes = Vec::with_capacity(entries.len());
    let mut lines = Vec::new();
    let mut guides: Vec<Guide> = Vec::new();
    for entry in entries {
        let issue = entry.issue;
        let blockers: Vec<String> = entry
            .open_blockers
            .iter()
            .map(|b| b.key().to_owned())
            .collect();
        let (claim_owner, branch) = match issue.claim() {
            Some(held) => (Some(held.owner.to_string()), held.branch()),
            None => (None, issue.where_branch()),
        };
        let mut provisional_owners: Vec<String> = issue
            .provisional_claims()
            .iter()
            .map(|held| held.owner.to_string())
            .collect();
        provisional_owners.sort();
        provisional_owners.dedup();
        if output == OutputMode::Human {
            guides.truncate(entry.depth.saturating_sub(1));
            let prefix = branch_prefix(&guides, entry.position);
            match entry.position {
                TreePosition::Root => {}
                TreePosition::Middle => guides.push(Guide::Vertical),
                TreePosition::Last => guides.push(Guide::Blank),
            }
            let epic_blockers: Vec<String>;
            let shown_blockers: &[String] =
                if issue.issue_type() == "epic" && !entry.open_blockers.is_empty() {
                    let children = st.children(issue.uid());
                    if children.is_empty() {
                        &blockers
                    } else {
                        let child_set: HashSet<EventId> = children.iter().copied().collect();
                        epic_blockers = entry
                            .open_blockers
                            .iter()
                            .filter(|b| !child_set.contains(&b.uid()))
                            .map(|b| b.key().to_owned())
                            .collect();
                        &epic_blockers
                    }
                } else {
                    &blockers
                };
            lines.push(render_line(
                &prefix,
                entry,
                claim_owner.as_deref(),
                &provisional_owners,
                branch.as_deref(),
                shown_blockers,
            ));
        }
        nodes.push(Value::from(TreeNode {
            id: issue.key().to_owned(),
            uid: issue.uid(),
            title: issue.title().to_owned(),
            status: issue.status().to_owned(),
            priority: Value::from(issue.priority().number()),
            issue_type: issue.issue_type().to_owned(),
            depth: entry.depth,
            parent: entry.parent.map(|p| p.key().to_owned()),
            blocked: !blockers.is_empty(),
            blocked_by: blockers,
            claim_owner,
            provisional_owners,
            branch,
            children_done: entry.children_done,
            children_total: entry.children_total,
            marker: entry.marker,
        }));
    }
    (nodes, lines)
}

fn branch_prefix(guides: &[Guide], position: TreePosition) -> String {
    let mut prefix = String::new();
    for &guide in guides {
        prefix.push_str(match guide {
            Guide::Vertical => "│   ",
            Guide::Blank => "    ",
        });
    }
    match position {
        TreePosition::Root => {}
        TreePosition::Middle => prefix.push_str("├── "),
        TreePosition::Last => prefix.push_str("└── "),
    }
    prefix
}

fn render_line(
    prefix: &str,
    entry: &TreeEntry<'_>,
    owner: Option<&str>,
    provisional_owners: &[String],
    branch: Option<&str>,
    blockers: &[String],
) -> Line {
    let issue = entry.issue;
    let (done, total) = (entry.children_done, entry.children_total);
    let marker = entry.marker;
    let status = issue.status();
    let priority = issue.priority().to_string();
    let mut line = Line::toned(Tone::Dim, prefix)
        .with(Tone::of_status(status), icon(status))
        .with(Tone::Plain, " ")
        .with(Tone::Id, issue.key())
        .with(Tone::Plain, " ")
        .with(Tone::of_priority(&priority), format!("[P{priority}]"))
        .with(Tone::Plain, " ")
        .with(Tone::Dim, format!("[{}]", issue.issue_type()))
        .with(Tone::Plain, format!(" - {}", issue.title()));
    if total > 0 {
        line.push(Tone::Dim, format!("  [{done}/{total}]"));
    }
    if let Some(owner) = owner {
        line.push(Tone::Who, format!(" @{owner}"));
    }
    if !provisional_owners.is_empty() {
        line.push(
            Tone::Who,
            format!(" (provisional: {})", provisional_owners.join(", ")),
        );
    }
    if let Some(branch) = branch {
        line.push(Tone::Dim, format!(" ({branch})"));
    }
    if !blockers.is_empty() {
        line.push(Tone::Warning, format!("  ⟵ {}", blockers.join(", ")));
    }
    match marker {
        NodeMarker::Normal => {}
        NodeMarker::Cycle => {
            line.push(Tone::Warning, "  ↻ cycle");
        }
        NodeMarker::Shared => {
            line.push(Tone::Dim, "  ↳ (see above)");
        }
    }
    line
}
