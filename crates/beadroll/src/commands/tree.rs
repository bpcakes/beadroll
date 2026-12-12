use std::collections::HashSet;
use std::ffi::OsString;

use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
pub(crate) use beadroll_core::query::TreeScope;
use beadroll_core::query::{NodeMarker, TreeEntry, TreePosition};
use beadroll_core::state::State;
use beadroll_core::view::icon;
use beadroll_store::view_outline;

use super::claims::IssueOwners;
use super::{
    Context, Failure, Line, Lookup, OutputMode, ProjectTarget, Reply, TREE_FIELDS, Tone,
    issue_summary, need_tracker, parse_fields,
};

pub(crate) struct TreeArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) scope: TreeScope,
    pub(crate) depth: Option<Int>,
    pub(crate) fields: Vec<OsString>,
    pub(crate) lookup: Lookup,
}

fn node_value(entry: &TreeEntry<'_>, blockers: Vec<String>, owners: IssueOwners<'_>) -> Value {
    let issue = entry.issue;
    let fields = issue_summary(issue)
        .with("priority", issue.priority().number())
        .with("issue_type", issue.issue_type())
        .with("depth", entry.depth as i64)
        .with_some("parent", entry.parent.map(|p| p.key()))
        .with("blocked", !blockers.is_empty())
        .with_non_empty("blocked_by", blockers);
    let mut fields = owners.append_to(fields);
    if entry.children_total > 0 {
        fields.set("children_done", entry.children_done as i64);
        fields.set("children_total", entry.children_total as i64);
    }
    match entry.marker {
        NodeMarker::Normal => {}
        NodeMarker::Cycle => {
            fields.set("cycle", true);
        }
        NodeMarker::Shared => {
            fields.set("shared", true);
        }
    }
    fields.into_value()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guide {
    Blank,
    Vertical,
}

pub(crate) fn tree(ctx: &Context<'_>, args: &TreeArgs) -> Result<Reply, Failure> {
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
    Ok(Reply::new(result, lines)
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
        let owners = IssueOwners::of(issue);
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
            lines.push(render_line(&prefix, entry, &owners, shown_blockers));
        }
        nodes.push(node_value(entry, blockers, owners));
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
    owners: &IssueOwners<'_>,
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
    if let Some(owner) = owners.confirmed {
        line.push(Tone::Who, format!(" @{owner}"));
    }
    if let Some(note) = owners.provisional_note() {
        line.push(Tone::Who, note);
    }
    if let Some(branch) = &owners.branch {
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
