use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::BlockerLists;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::icon;
use beadroll_store::view_outline;

use super::{
    Context, Failure, Line, Lookup, Outcome, Tone, need_tracker, parse_fields, project_value,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TreeScope {
    #[default]
    Open,
    All,
}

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
    branch: Option<String>,
    children_done: usize,
    children_total: usize,
    cycle: bool,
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
            .with_some("branch", node.branch)
            .with_some(
                "children_done",
                (node.children_total > 0).then_some(Value::from(node.children_done as i64)),
            )
            .with_some(
                "children_total",
                (node.children_total > 0).then_some(Value::from(node.children_total as i64)),
            )
            .with_some("cycle", node.cycle.then_some(Value::Bool(true)))
            .into_value()
    }
}

pub(crate) fn tree(ctx: &Context<'_>, args: &TreeArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.fields)?;
    let max_depth = match args.depth.as_ref() {
        Some(n) if n.as_i128() < 0 => {
            return Err(Failure::new(Code::Validation, "--depth cannot be negative"));
        }
        Some(n) if n.as_i128() > 0 => Some(usize::try_from(n.as_i128()).unwrap_or(usize::MAX)),
        _ => None,
    };
    let root_ref = args.lookup.parse_optional(args.root.as_deref())?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let roots: Vec<&Issue> = match root_ref {
        Some(target) => vec![target.resolve(&st)?],
        None => root_issues(&st, args.scope),
    };
    let lists = st.blocker_lists();
    let progress = descendant_counts(&st);
    let mut lines = Vec::new();
    let mut nodes = Vec::new();
    let mut root_ids = Vec::with_capacity(roots.len());
    for root in roots {
        root_ids.push(root.key().to_owned());
        let mut walker = Walker {
            st: &st,
            lists: &lists,
            progress: &progress,
            scope: args.scope,
            max_depth,
            lines: &mut lines,
            nodes: &mut nodes,
        };
        let mut trail = HashSet::new();
        walker.visit(root, None, 0, &[], Position::Root, &mut trail);
    }
    if lines.is_empty() {
        lines.push("No issues".into());
    }
    let nodes_val = match projected.as_deref() {
        Some(fields) => project_value(Value::Array(nodes), fields),
        None => Value::Array(nodes),
    };
    let result = Fields::new()
        .with("roots", root_ids)
        .with("nodes", nodes_val)
        .into_value();
    Ok(Outcome::new(result, lines).answered_from(st))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Root,
    Middle,
    Last,
}

struct Walker<'a> {
    st: &'a State,
    lists: &'a BlockerLists<'a>,
    progress: &'a HashMap<EventId, (usize, usize)>,
    scope: TreeScope,
    max_depth: Option<usize>,
    lines: &'a mut Vec<Line>,
    nodes: &'a mut Vec<Value>,
}

impl<'a> Walker<'a> {
    fn visit(
        &mut self,
        issue: &'a Issue,
        parent: Option<&str>,
        depth: usize,
        guides: &[bool],
        position: Position,
        trail: &mut HashSet<EventId>,
    ) {
        let cycle = !trail.insert(issue.uid());
        let blockers: Vec<String> = if self.st.is_done(issue) {
            Vec::new()
        } else {
            self.lists
                .of(issue)
                .into_iter()
                .map(|b| b.key().to_owned())
                .collect()
        };
        let (done, total) = self.progress.get(&issue.uid()).copied().unwrap_or((0, 0));
        let claim_owner = issue.claim().map(|c| c.owner.to_string());
        let branch = issue
            .where_()
            .and_then(|p| p.get("branch"))
            .filter(|b| b.truthy())
            .map(beadroll_core::text::str_of);
        let prefix = branch_prefix(guides, position);
        let marker = if cycle {
            CycleMarker::Cycle
        } else {
            CycleMarker::Normal
        };
        self.lines.push(render_line(
            &prefix,
            issue,
            (done, total),
            claim_owner.as_deref(),
            branch.as_deref(),
            &blockers,
            marker,
        ));
        self.nodes.push(Value::from(TreeNode {
            id: issue.key().to_owned(),
            uid: issue.uid(),
            title: issue.title().to_owned(),
            status: issue.status().to_owned(),
            priority: issue.priority().to_value(),
            issue_type: issue.issue_type().to_owned(),
            depth,
            parent: parent.map(str::to_owned),
            blocked: !blockers.is_empty(),
            blocked_by: blockers,
            claim_owner,
            branch,
            children_done: done,
            children_total: total,
            cycle,
        }));
        if cycle || self.max_depth.is_some_and(|cap| depth >= cap) {
            return;
        }
        let children = visible_children(self.st, issue.uid(), self.scope);
        let mut next_guides = guides.to_vec();
        if position != Position::Root {
            next_guides.push(position == Position::Middle);
        }
        let last = children.len().saturating_sub(1);
        for (index, child) in children.into_iter().enumerate() {
            let pos = if index == last {
                Position::Last
            } else {
                Position::Middle
            };
            self.visit(
                child,
                Some(issue.key()),
                depth + 1,
                &next_guides,
                pos,
                trail,
            );
        }
        trail.remove(&issue.uid());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CycleMarker {
    Normal,
    Cycle,
}

fn branch_prefix(guides: &[bool], position: Position) -> String {
    let mut prefix = String::new();
    for &continues in guides {
        prefix.push_str(if continues { "│   " } else { "    " });
    }
    match position {
        Position::Root => {}
        Position::Middle => prefix.push_str("├── "),
        Position::Last => prefix.push_str("└── "),
    }
    prefix
}

fn render_line(
    prefix: &str,
    issue: &Issue,
    (done, total): (usize, usize),
    owner: Option<&str>,
    branch: Option<&str>,
    blockers: &[String],
    marker: CycleMarker,
) -> Line {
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
    if let Some(branch) = branch {
        line.push(Tone::Dim, format!(" ({branch})"));
    }
    if !blockers.is_empty() && issue.issue_type() != "epic" {
        line.push(Tone::Warning, format!("  ⟵ {}", blockers.join(", ")));
    }
    if marker == CycleMarker::Cycle {
        line.push(Tone::Warning, "  ↻ cycle");
    }
    line
}

fn root_issues(st: &State, scope: TreeScope) -> Vec<&Issue> {
    let visible: BTreeSet<EventId> = st
        .issues()
        .filter(|i| scope == TreeScope::All || !st.is_done(i))
        .map(Issue::uid)
        .collect();
    let mut roots: Vec<&Issue> = st
        .issues()
        .filter(|i| visible.contains(&i.uid()))
        .filter(|i| !st.parents_of(i).iter().any(|p| visible.contains(&p.uid())))
        .collect();
    beadroll_core::query::sort_for_listing(&mut roots);
    roots
}

fn visible_children(st: &State, uid: EventId, scope: TreeScope) -> Vec<&Issue> {
    let mut children: Vec<&Issue> = st
        .children(uid)
        .iter()
        .filter_map(|child| st.issue(*child))
        .filter(|child| scope == TreeScope::All || !st.is_done(child))
        .collect();
    beadroll_core::query::sort_for_listing(&mut children);
    children
}

fn descendant_counts(st: &State) -> HashMap<EventId, (usize, usize)> {
    let mut out = HashMap::new();
    for issue in st.issues() {
        if st.children(issue.uid()).is_empty() {
            continue;
        }
        let descendants = st.descendants(issue.uid());
        let done = descendants
            .iter()
            .filter_map(|uid| st.issue(*uid))
            .filter(|child| st.is_done(child))
            .count();
        out.insert(issue.uid(), (done, descendants.len()));
    }
    out
}
