use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::event::{BLOCKS, PARENT_CHILD};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_core::query::{Edges, GraphChange, OtherParents, blocking};
use beadroll_core::state::{Edge, Issue, State, Target};
use beadroll_core::view::Brief;
use beadroll_store::view_outline;
use beadroll_sync::writing_spent;

use super::{
    Context, Failure, IssueRef, Line, Lookup, Outcome, Retryability, TextValidity, Tone, arg_text,
    edge_data, encodable, need_tracker, remove_edge, row,
};

struct CyclesResult {
    cycles: Vec<Vec<String>>,
}

impl From<CyclesResult> for Value {
    fn from(result: CyclesResult) -> Value {
        let count = result.cycles.len() as i64;
        Fields::new()
            .with("cycles", result.cycles)
            .with("count", count)
            .into_value()
    }
}

struct TreeNode {
    brief: Brief,
    depth: usize,
    again: bool,
}

impl From<TreeNode> for Value {
    fn from(node: TreeNode) -> Value {
        node.brief
            .into_fields()
            .with("depth", node.depth as i64)
            .with_some("again", node.again.then_some(true))
            .into_value()
    }
}

struct TreeResult {
    tree: Vec<String>,
    nodes: Vec<Value>,
}

impl From<TreeResult> for Value {
    fn from(result: TreeResult) -> Value {
        Fields::new()
            .with("tree", result.tree)
            .with("nodes", Value::Array(result.nodes))
            .into_value()
    }
}

struct DepTree {
    lines: Vec<Line>,
    nodes: Vec<Value>,
}

struct DepChanged {
    issue_id: String,
    depends_on_id: String,
    action: &'static str,
}

impl From<DepChanged> for Value {
    fn from(changed: DepChanged) -> Value {
        Fields::new()
            .with("issue_id", changed.issue_id)
            .with("depends_on_id", changed.depends_on_id)
            .with("action", changed.action)
            .into_value()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Add,
    Remove,
    Rm,
    List,
    Tree,
    Cycles,
}

impl Action {
    const ALL: [Action; 6] = [
        Action::Add,
        Action::Remove,
        Action::Rm,
        Action::List,
        Action::Tree,
        Action::Cycles,
    ];

    fn word(self) -> &'static str {
        match self {
            Action::Add => "add",
            Action::Remove => "remove",
            Action::Rm => "rm",
            Action::List => "list",
            Action::Tree => "tree",
            Action::Cycles => "cycles",
        }
    }

    fn named(word: &OsStr) -> Option<Action> {
        (Action::ALL.into_iter()).find(|action| word.as_bytes() == action.word().as_bytes())
    }
}

pub(crate) fn dep(
    ctx: &Context<'_>,
    words: &[OsString],
    kind: Option<&OsStr>,
    edges: Edges,
    lookup: Lookup,
) -> Result<Outcome, Failure> {
    let (action, words) = match words.split_first() {
        Some((first, rest)) if let Some(action) = Action::named(first) => (action, rest),
        _ => (Action::List, words),
    };
    if edges == Edges::Blocking && action != Action::Cycles {
        return Err(Failure::new(
            Code::Validation,
            "--blocking-only requires bead dep cycles",
        ));
    }
    if matches!(action, Action::Add | Action::Remove | Action::Rm) {
        return change(ctx, action, words, kind, lookup);
    }
    if kind.is_some() {
        return Err(Failure::new(
            Code::Validation,
            "--type requires bead dep add ISSUE DEPENDS_ON or bead dep remove ISSUE DEPENDS_ON",
        ));
    }
    if action == Action::Cycles && !words.is_empty() {
        return Err(Failure::new(Code::Validation, "usage: bead dep cycles"));
    }
    if action != Action::Cycles && words.len() > 1 {
        let usage = if action == Action::List {
            "usage: bead dep [list] ISSUE; to add a dependency, use: bead dep add ISSUE DEPENDS_ON"
        } else {
            "usage: bead dep tree ISSUE"
        };
        return Err(Failure::new(Code::Validation, usage));
    }
    let target = (action != Action::Cycles)
        .then(|| words.first())
        .flatten()
        .map(|key| lookup.parse(key))
        .transpose()?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    if action == Action::Cycles {
        let cycles = st.cycles(edges);
        let mut lines: Vec<String> = cycles
            .iter()
            .map(|cycle| {
                let mut around = cycle.clone();
                around.extend(cycle.first().cloned());
                around.join(" -> ")
            })
            .collect();
        if lines.is_empty() {
            lines.push("No cycles".to_owned());
        }
        return Ok(Outcome::new(CyclesResult { cycles }, lines).answered_from(st));
    }
    let Some(target) = target else {
        return Err(Failure::new(
            Code::Validation,
            format!("usage: bead dep {} ISSUE", action.word()),
        ));
    };
    let issue = target.resolve(&st)?;
    if action == Action::Tree {
        let built = tree(&st, issue);
        let result = TreeResult {
            tree: built.lines.iter().map(Line::text).collect(),
            nodes: built.nodes,
        };
        return Ok(Outcome::new(result, built.lines).answered_from(st));
    }
    let summary = st.dependency_summary(issue);
    let mut lines: Vec<String> = Vec::new();
    for d in &summary.dependencies {
        lines.push(format!("depends on {} ({})", d.id, d.dependency_type));
    }
    for d in &summary.unresolved_dependencies {
        lines.push(format!(
            "depends on {} ({}, not an issue yet)",
            d.id, d.dependency_type
        ));
    }
    for d in &summary.dependents {
        lines.push(format!("needed by {} ({})", d.id, d.dependency_type));
    }
    if lines.is_empty() {
        lines.push("No dependencies".to_owned());
    }
    Ok(Outcome::new(summary, lines).answered_from(st))
}

fn tree(st: &State, issue: &Issue) -> DepTree {
    let mut lines = Vec::new();
    let mut nodes = Vec::new();
    let mut seen: BTreeSet<EventId> = BTreeSet::new();
    let mut work: Vec<(&Issue, usize)> = vec![(issue, 0)];
    while let Some((node, depth)) = work.pop() {
        lines.push(Line::toned(Tone::Plain, "  ".repeat(depth)).then(row(st, node)));
        let again = !seen.insert(node.uid());
        nodes.push(Value::from(TreeNode {
            brief: st.brief(node),
            depth,
            again,
        }));
        if again {
            continue;
        }
        let mut edges: Vec<&Edge> = node.deps().keys().collect();
        edges.sort();
        let children: Vec<&Issue> = edges
            .into_iter()
            .filter_map(|edge| st.target(edge.to()))
            .collect();
        work.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
    }
    DepTree { lines, nodes }
}

fn planned_edge(issue: &Issue, target: &Issue, kind: &str) -> Option<GraphChange> {
    if blocking(kind) {
        Some(GraphChange::Prerequisite {
            issue: issue.uid(),
            target: target.uid(),
        })
    } else if kind == PARENT_CHILD {
        Some(GraphChange::Parent {
            child: issue.uid(),
            parent: target.uid(),
            others: OtherParents::Kept,
        })
    } else {
        None
    }
}

fn cycle_failure(
    st: &State,
    issue: &Issue,
    target: &Issue,
    planned: Option<GraphChange>,
) -> Failure {
    let witness = if issue.uid() == target.uid() {
        Some(vec![issue.key().to_owned(), issue.key().to_owned()])
    } else {
        planned.and_then(|change| st.cycle_witness(change))
    };
    let mut failure = Failure::new(
        Code::Cycle,
        format!(
            "{} -> {} would create a dependency cycle",
            issue.key(),
            target.key()
        ),
    )
    .with_retryable(Retryability::NotRetryable);
    if let Some(cycle) = witness {
        failure = failure
            .with_details(Fields::new().with("cycle", cycle).into_value())
            .with_hint("inspect the cycle path in `details.cycle` and adjust dependencies");
    }
    failure
}

fn change(
    ctx: &Context<'_>,
    action: Action,
    words: &[OsString],
    kind: Option<&OsStr>,
    lookup: Lookup,
) -> Result<Outcome, Failure> {
    let [issue_key, target_key] = words else {
        return Err(Failure::new(
            Code::Validation,
            format!("usage: bead dep {} ISSUE DEPENDS_ON", action.word()),
        ));
    };
    let issue_target = lookup.parse(issue_key)?;
    let dep_target = lookup.parse(target_key)?;
    let (kind, validity) = match kind.filter(|kind| !kind.is_empty()) {
        Some(kind) => {
            let (text, valid) = arg_text(kind);
            (Some(text), valid)
        }
        None => (None, TextValidity::Utf8),
    };
    let ((issue_key, shown), spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        let (st, mut tx) = tx.lend()?;
        need_tracker(st)?;
        let issue = issue_target.resolve(st)?;
        let uid = issue.uid().to_string();
        let target = resolve_dep_target(st, issue, &dep_target, action)?;
        let shown = match (action, target) {
            (Action::Add, DepTarget::Issue(target)) => {
                let kind = kind.as_deref().unwrap_or(BLOCKS);
                let planned = planned_edge(issue, target, kind);
                if issue.uid() == target.uid()
                    || planned.is_some_and(|change| st.would_wait_for_itself(change))
                {
                    return Err(cycle_failure(st, issue, target, planned));
                }
                let edge = edge_data(&target.uid().to_string(), kind);
                tx.emit(OpName::DepAdd, Some(&uid), edge, None)?;
                encodable(validity)?;
                target.key().to_owned()
            }
            (_, DepTarget::Dangling(key)) => {
                let data = Fields::new()
                    .with("key", key.as_str())
                    .with("type", kind.clone().map_or(Value::Null, Value::from))
                    .into_object();
                tx.emit(OpName::DepRemove, Some(&uid), data, None)?;
                encodable(validity)?;
                key
            }
            (_, DepTarget::Issue(target)) => {
                let to = Target::Id(target.uid());
                let depends = (issue.deps().keys()).any(|edge| {
                    *edge.to() == to && kind.as_deref().is_none_or(|k| k == edge.kind())
                });
                if !depends {
                    let of_kind = kind
                        .as_deref()
                        .map_or_else(String::new, |k| format!(" ({k})"));
                    return Err(Failure::new(
                        Code::Validation,
                        format!(
                            "{} does not depend on {}{of_kind}",
                            issue.key(),
                            target.key()
                        ),
                    ));
                }
                remove_edge(&mut tx, st, issue, &to, kind.as_deref())?;
                encodable(validity)?;
                target.key().to_owned()
            }
        };
        Ok::<_, Failure>((issue.key().to_owned(), shown))
    })?;
    let done = if action == Action::Add {
        "now depends on"
    } else {
        "no longer depends on"
    };
    let line = format!("{issue_key} {done} {shown}");
    let result = DepChanged {
        issue_id: issue_key,
        depends_on_id: shown,
        action: action.word(),
    };
    Ok(Outcome::new(result, vec![line]).wrote_in(spent))
}

enum DepTarget<'s> {
    Issue(&'s Issue),
    Dangling(String),
}

fn resolve_dep_target<'s>(
    st: &'s State,
    issue: &Issue,
    dep_target: &IssueRef,
    action: Action,
) -> Result<DepTarget<'s>, Failure> {
    match dep_target.resolve(st) {
        Ok(target) => Ok(DepTarget::Issue(target)),
        Err(failure) => match (dep_target, action) {
            (IssueRef::Key(target_key), Action::Remove | Action::Rm) => {
                match dangling_key(st, issue, target_key) {
                    Some(key) => Ok(DepTarget::Dangling(key)),
                    None => Err(failure),
                }
            }
            _ => Err(failure),
        },
    }
}

fn dangling_key(st: &State, issue: &Issue, given: &OsStr) -> Option<String> {
    let given = given.to_str()?;
    let prefixed = format!("{}-{given}", st.key_prefix());
    issue.dangling().iter().find_map(|d| {
        let key = d.depends_on_id();
        (key == given || key == prefixed).then(|| key.to_owned())
    })
}
