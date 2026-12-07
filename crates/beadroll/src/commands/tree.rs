use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::BlockerLists;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::icon;
use beadroll_store::view_outline;

use super::{
    Context, Failure, Line, Lookup, Outcome, OutputMode, Tone, need_tracker, parse_fields,
    project_value,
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

pub(crate) fn tree(ctx: &Context<'_>, args: &TreeArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.fields)?;
    let max_depth = match args.depth.as_ref() {
        Some(n) if n.as_i128() < 0 => {
            return Err(Failure::new(Code::Validation, "--depth cannot be negative"));
        }
        Some(n) => Some(usize::try_from(n.as_i128()).unwrap_or(usize::MAX)),
        None => None,
    };
    let root_ref = args.lookup.parse_optional(args.root.as_deref())?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let roots: Vec<&Issue> = match root_ref {
        Some(target) => vec![target.resolve(&st)?],
        None => root_issues(&st, args.scope),
    };
    let lists = st.blocker_lists();
    let mut lines = Vec::new();
    let mut nodes = Vec::new();
    let mut root_ids = Vec::with_capacity(roots.len());
    let mut walker = Walker {
        st: &st,
        lists: &lists,
        progress: ProgressCache::new(&st),
        scope: args.scope,
        output: ctx.output,
        max_depth,
        expanded: HashMap::new(),
        lines: &mut lines,
        nodes: &mut nodes,
    };
    for root in roots {
        root_ids.push(root.key().to_owned());
        walker.walk_root(root);
    }
    if ctx.output == OutputMode::Human && lines.is_empty() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guide {
    Blank,
    Vertical,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeMarker {
    Normal,
    Cycle,
    Shared,
}

enum WalkStep<'a> {
    Enter {
        issue: &'a Issue,
        parent: Option<&'a str>,
        depth: usize,
        guides: Vec<Guide>,
        position: Position,
    },
    Exit(EventId),
}

struct Walker<'a> {
    st: &'a State,
    lists: &'a BlockerLists<'a>,
    progress: ProgressCache<'a>,
    scope: TreeScope,
    output: OutputMode,
    max_depth: Option<usize>,
    expanded: HashMap<EventId, usize>,
    lines: &'a mut Vec<Line>,
    nodes: &'a mut Vec<Value>,
}

impl<'a> Walker<'a> {
    fn walk_root(&mut self, root: &'a Issue) {
        let mut trail = HashSet::new();
        let mut stack = vec![WalkStep::Enter {
            issue: root,
            parent: None,
            depth: 0,
            guides: Vec::new(),
            position: Position::Root,
        }];
        while let Some(step) = stack.pop() {
            match step {
                WalkStep::Exit(uid) => {
                    trail.remove(&uid);
                }
                WalkStep::Enter {
                    issue,
                    parent,
                    depth,
                    guides,
                    position,
                } => {
                    let uid = issue.uid();
                    let remaining = self
                        .max_depth
                        .map_or(usize::MAX, |cap| cap.saturating_sub(depth));
                    let marker = if trail.contains(&uid) {
                        NodeMarker::Cycle
                    } else if self
                        .expanded
                        .get(&uid)
                        .is_some_and(|&prev| prev >= remaining)
                    {
                        NodeMarker::Shared
                    } else {
                        NodeMarker::Normal
                    };
                    self.emit(issue, parent, depth, &guides, position, marker);
                    if marker != NodeMarker::Normal || remaining == 0 {
                        continue;
                    }
                    let children = visible_children(self.st, uid, self.scope);
                    if children.is_empty() {
                        continue;
                    }
                    self.expanded.insert(uid, remaining);
                    trail.insert(uid);
                    stack.push(WalkStep::Exit(uid));
                    let next_guides = if self.output == OutputMode::Human {
                        let mut next = guides;
                        match position {
                            Position::Root => {}
                            Position::Middle => next.push(Guide::Vertical),
                            Position::Last => next.push(Guide::Blank),
                        }
                        next
                    } else {
                        Vec::new()
                    };
                    let last = children.len().saturating_sub(1);
                    for (index, child) in children.into_iter().enumerate().rev() {
                        let pos = if index == last {
                            Position::Last
                        } else {
                            Position::Middle
                        };
                        stack.push(WalkStep::Enter {
                            issue: child,
                            parent: Some(issue.key()),
                            depth: depth + 1,
                            guides: if self.output == OutputMode::Human {
                                next_guides.clone()
                            } else {
                                Vec::new()
                            },
                            position: pos,
                        });
                    }
                }
            }
        }
    }

    fn emit(
        &mut self,
        issue: &'a Issue,
        parent: Option<&str>,
        depth: usize,
        guides: &[Guide],
        position: Position,
        marker: NodeMarker,
    ) {
        let blockers: Vec<String> = if self.st.is_done(issue) {
            Vec::new()
        } else {
            self.lists
                .of(issue)
                .into_iter()
                .map(|b| b.key().to_owned())
                .collect()
        };
        let (done, total) = self.progress.of(issue.uid());
        let claim_owner = issue.claim().map(|c| c.owner.to_string());
        let branch = issue
            .where_()
            .and_then(|p| p.get("branch"))
            .filter(|b| b.truthy())
            .map(beadroll_core::text::str_of);
        if self.output == OutputMode::Human {
            let prefix = branch_prefix(guides, position);
            self.lines.push(render_line(
                &prefix,
                issue,
                (done, total),
                claim_owner.as_deref(),
                branch.as_deref(),
                &blockers,
                marker,
            ));
        }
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
            marker,
        }));
    }
}

fn branch_prefix(guides: &[Guide], position: Position) -> String {
    let mut prefix = String::new();
    for &guide in guides {
        prefix.push_str(match guide {
            Guide::Vertical => "│   ",
            Guide::Blank => "    ",
        });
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
    marker: NodeMarker,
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

fn root_issues(st: &State, scope: TreeScope) -> Vec<&Issue> {
    let mut visible: Vec<&Issue> = st
        .issues()
        .filter(|i| scope == TreeScope::All || !st.is_done(i))
        .collect();
    beadroll_core::query::sort_for_listing(&mut visible);
    let rank: HashMap<EventId, usize> = visible
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let mut roots: Vec<&Issue> = visible
        .iter()
        .copied()
        .filter(|i| !st.parents_of(i).iter().any(|p| rank.contains_key(&p.uid())))
        .collect();
    let mut covered = HashSet::new();
    for &root in &roots {
        mark_reachable(st, root.uid(), &rank, &mut covered);
    }
    if covered.len() < visible.len() {
        roots.extend(source_cycle_roots(st, &visible, &covered));
    }
    roots
}

fn source_cycle_roots<'a>(
    st: &'a State,
    visible: &[&'a Issue],
    covered: &HashSet<EventId>,
) -> Vec<&'a Issue> {
    let uncovered: Vec<&'a Issue> = visible
        .iter()
        .copied()
        .filter(|issue| !covered.contains(&issue.uid()))
        .collect();
    let local: HashMap<EventId, usize> = uncovered
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let edges: Vec<Vec<usize>> = uncovered
        .iter()
        .map(|issue| {
            st.children(issue.uid())
                .iter()
                .filter_map(|child| local.get(child).copied())
                .collect()
        })
        .collect();
    let indices: Vec<usize> = (0..uncovered.len()).collect();
    let mut sccs = beadroll_core::query::strongly_connected(&indices, &|&at| edges[at].clone());
    let mut comp = vec![usize::MAX; uncovered.len()];
    for (scc_idx, members) in sccs.iter().enumerate() {
        for &node in members {
            comp[node] = scc_idx;
        }
    }
    for (node, slot) in comp.iter_mut().enumerate() {
        if *slot == usize::MAX {
            *slot = sccs.len();
            sccs.push(vec![node]);
        }
    }
    let mut has_incoming = vec![false; sccs.len()];
    for (from, targets) in edges.iter().enumerate() {
        for &to in targets {
            if comp[from] != comp[to] {
                has_incoming[comp[to]] = true;
            }
        }
    }
    let mut chosen: Vec<usize> = sccs
        .iter()
        .enumerate()
        .filter(|&(idx, _)| !has_incoming[idx])
        .filter_map(|(_, members)| members.iter().copied().min())
        .collect();
    chosen.sort_unstable();
    chosen.into_iter().map(|idx| uncovered[idx]).collect()
}

fn mark_reachable(
    st: &State,
    start: EventId,
    visible: &HashMap<EventId, usize>,
    covered: &mut HashSet<EventId>,
) {
    if !covered.insert(start) {
        return;
    }
    let mut queue = VecDeque::from([start]);
    while let Some(uid) = queue.pop_front() {
        for &child in st.children(uid) {
            if visible.contains_key(&child) && covered.insert(child) {
                queue.push_back(child);
            }
        }
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    Active,
    Done,
}

struct ProgressCache<'a> {
    st: &'a State,
    memo: HashMap<EventId, (usize, usize)>,
}

impl<'a> ProgressCache<'a> {
    fn new(st: &'a State) -> ProgressCache<'a> {
        ProgressCache {
            st,
            memo: HashMap::new(),
        }
    }

    fn of(&mut self, uid: EventId) -> (usize, usize) {
        if self.st.children(uid).is_empty() {
            return (0, 0);
        }
        if let Some(&cached) = self.memo.get(&uid) {
            return cached;
        }
        let (done, total) = self.compute(uid);
        (done, total)
    }

    fn compute(&mut self, uid: EventId) -> (usize, usize) {
        let mut visit: HashMap<EventId, Visit> = HashMap::from([(uid, Visit::Active)]);
        let mut in_seen: HashMap<EventId, usize> = HashMap::new();
        let mut post_order: Vec<EventId> = Vec::new();
        let mut has_revisit = false;
        let mut has_cycle = false;
        let mut stack = vec![(uid, 0usize)];
        while let Some((node, next)) = stack.last_mut() {
            let cur = *node;
            if let Some(&child) = self.st.children(cur).get(*next) {
                *next += 1;
                *in_seen.entry(child).or_insert(0) += 1;
                match visit.get(&child).copied() {
                    None => {
                        visit.insert(child, Visit::Active);
                        stack.push((child, 0));
                    }
                    Some(Visit::Active) => {
                        has_revisit = true;
                        has_cycle = true;
                    }
                    Some(Visit::Done) => has_revisit = true,
                }
            } else {
                visit.insert(cur, Visit::Done);
                post_order.push(cur);
                stack.pop();
            }
        }
        if !has_revisit {
            let mut local: HashMap<EventId, (usize, usize)> =
                HashMap::with_capacity(post_order.len());
            for node in post_order {
                let counts = self.sum_children(node, &local);
                local.insert(node, counts);
            }
            let answer = local.get(&uid).copied().unwrap_or((0, 0));
            self.memo.extend(local);
            return answer;
        }
        visit.remove(&uid);
        let done = visit
            .keys()
            .filter(|&&d| self.st.issue(d).is_some_and(|i| self.st.is_done(i)))
            .count();
        let answer = (done, visit.len());
        self.memo.insert(uid, answer);
        if !has_cycle {
            self.memoize_dag_reusable(uid, answer, &post_order, &in_seen);
        } else {
            self.memoize_cycle_scc(uid, answer, &post_order, &in_seen);
            self.memoize_leading_chain(uid, answer, &in_seen);
        }
        answer
    }

    fn memoize_dag_reusable(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        post_order: &[EventId],
        in_seen: &HashMap<EventId, usize>,
    ) {
        let mut pure: HashMap<EventId, (usize, usize)> = HashMap::new();
        for &node in post_order {
            let children = self.st.children(node);
            if children
                .iter()
                .all(|c| in_seen.get(c).copied() == Some(1) && pure.contains_key(c))
            {
                let counts = self.sum_children(node, &pure);
                pure.insert(node, counts);
                if !children.is_empty() {
                    self.memo.insert(node, counts);
                }
            }
        }
        if in_seen.get(&start).copied().unwrap_or(0) != 0 {
            return;
        }
        let (mut cur, mut cur_done, mut cur_total) = (start, start_counts.0, start_counts.1);
        loop {
            let mut heavy: Option<EventId> = None;
            let mut side_done = 0usize;
            let mut side_total = 0usize;
            let mut reusable = true;
            for &child in self.st.children(cur) {
                if in_seen.get(&child).copied() != Some(1) {
                    reusable = false;
                    break;
                }
                if let Some(&(cd, ct)) = pure.get(&child) {
                    let child_done =
                        usize::from(self.st.issue(child).is_some_and(|i| self.st.is_done(i)));
                    side_done += child_done + cd;
                    side_total += 1 + ct;
                } else if heavy.is_none() {
                    heavy = Some(child);
                } else {
                    reusable = false;
                    break;
                }
            }
            let Some(next) = heavy.filter(|_| reusable) else {
                break;
            };
            let next_done_self =
                usize::from(self.st.issue(next).is_some_and(|i| self.st.is_done(i)));
            cur_done = cur_done.saturating_sub(side_done + next_done_self);
            cur_total = cur_total.saturating_sub(side_total + 1);
            if self.memo.insert(next, (cur_done, cur_total)).is_some() {
                break;
            }
            cur = next;
        }
    }

    fn memoize_cycle_scc(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        post_order: &[EventId],
        in_seen: &HashMap<EventId, usize>,
    ) {
        if in_seen.get(&start).copied().unwrap_or(0) == 0 {
            return;
        }
        let start_done = usize::from(self.st.issue(start).is_some_and(|i| self.st.is_done(i)));
        let all_done = start_counts.0 + start_done;
        let all_total = start_counts.1 + 1;
        let mut rev: HashMap<EventId, Vec<EventId>> = HashMap::with_capacity(post_order.len());
        for &node in post_order {
            for &child in self.st.children(node) {
                rev.entry(child).or_default().push(node);
            }
        }
        let mut scc = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            if let Some(parents) = rev.get(&cur) {
                for &parent in parents {
                    if scc.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        for member in scc {
            let member_done =
                usize::from(self.st.issue(member).is_some_and(|i| self.st.is_done(i)));
            self.memo.insert(
                member,
                (
                    all_done.saturating_sub(member_done),
                    all_total.saturating_sub(1),
                ),
            );
        }
    }

    fn memoize_leading_chain(
        &mut self,
        start: EventId,
        start_counts: (usize, usize),
        in_seen: &HashMap<EventId, usize>,
    ) {
        if in_seen.get(&start).copied().unwrap_or(0) != 0 {
            return;
        }
        let (mut cur, mut cur_done, mut cur_total) = (start, start_counts.0, start_counts.1);
        while let [child] = self.st.children(cur) {
            if in_seen.get(child).copied() != Some(1) {
                break;
            }
            let child_done = usize::from(self.st.issue(*child).is_some_and(|i| self.st.is_done(i)));
            cur_done = cur_done.saturating_sub(child_done);
            cur_total = cur_total.saturating_sub(1);
            if self.memo.insert(*child, (cur_done, cur_total)).is_some() {
                break;
            }
            cur = *child;
        }
    }

    fn sum_children(
        &self,
        node: EventId,
        local: &HashMap<EventId, (usize, usize)>,
    ) -> (usize, usize) {
        let mut done = 0usize;
        let mut total = 0usize;
        for &child in self.st.children(node) {
            let (cd, ct) = local.get(&child).copied().unwrap_or((0, 0));
            let child_done = usize::from(self.st.issue(child).is_some_and(|i| self.st.is_done(i)));
            done += child_done + cd;
            total += 1 + ct;
        }
        (done, total)
    }
}
