mod dependents;
mod details;
mod types;

use crate::event::{EXPORT_FIELDS, Field};
use crate::json::Value;
use crate::state::{Comment, HydratedIssue, Issue, State, branch_value};
use crate::text::str_of;

pub use dependents::Dependents;
pub use details::Details;
pub use types::{
    Brief, ClaimView, ClosedOn, CommentView, DependencySummary, DependencyView, Detail, Merged,
    UnresolvedDependency,
};

pub fn icon(status: &str) -> &'static str {
    match status {
        "open" => "○",
        "in_progress" => "◐",
        "blocked" => "●",
        "deferred" => "❄",
        "closed" => "✓",
        "tombstone" => "✗",
        _ => "?",
    }
}

fn field(issue: &Issue, name: Field) -> Value {
    issue.field(name).cloned().unwrap_or(Value::Null)
}

fn assignee(issue: &Issue) -> Option<Value> {
    issue.get(Field::Assignee).filter(|a| a.truthy()).cloned()
}

fn labels(issue: &Issue) -> Vec<String> {
    issue.labels().iter().cloned().collect()
}

fn branch(issue: &Issue) -> Option<Value> {
    issue.where_().and_then(branch_value).cloned()
}

fn disputed(st: &State, issue: &Issue) -> Vec<String> {
    let mut names: Vec<String> = (st.disputed_fields(issue).into_iter())
        .map(|field| field.name().to_owned())
        .collect();
    names.sort();
    names
}

impl State {
    pub fn brief(&self, issue: &Issue) -> Brief {
        Brief {
            id: issue.key().to_owned(),
            uid: issue.uid(),
            title: field(issue, Field::Title),
            status: field(issue, Field::Status),
            priority: field(issue, Field::Priority),
            issue_type: field(issue, Field::IssueType),
            assignee: assignee(issue),
            labels: labels(issue),
            branch: branch(issue),
            conflicted: disputed(self, issue),
            created_at: field(issue, Field::CreatedAt),
            updated_at: field(issue, Field::UpdatedAt),
        }
    }

    pub fn brief_field(&self, issue: &Issue, name: &str) -> Option<Value> {
        let non_empty = |items: Vec<String>| (!items.is_empty()).then(|| Value::from(items));
        match name {
            "id" => Some(Value::from(issue.key())),
            "uid" => Some(Value::from(issue.uid().to_string())),
            "assignee" => assignee(issue),
            "labels" => non_empty(labels(issue)),
            "branch" => branch(issue),
            "conflicted" => non_empty(disputed(self, issue)),
            _ if Brief::FIELD_NAMES.contains(&name) => Some(field(issue, Field::from_name(name)?)),
            _ => None,
        }
    }

    pub fn detail(&self, issue: HydratedIssue<'_>) -> Detail {
        self.detail_with(issue, &self.dependents_of([issue.as_issue()]))
    }

    pub fn detail_with(&self, issue: HydratedIssue<'_>, dependents: &Dependents<'_>) -> Detail {
        let blocked = if self.is_blocked(issue.as_issue()) {
            BlockedState::Blocked
        } else {
            BlockedState::Free
        };
        self.detail_judged(issue, dependents, blocked)
    }

    pub(super) fn detail_judged(
        &self,
        hydrated: HydratedIssue<'_>,
        dependents: &Dependents<'_>,
        blocked: BlockedState,
    ) -> Detail {
        let issue = hydrated.as_issue();
        let fields = EXPORT_FIELDS
            .into_iter()
            .filter_map(|name| {
                let value = issue.get(name).filter(|value| **value != Value::from(""))?;
                Some((name, value.clone()))
            })
            .collect();
        let parents = self
            .parents_of(issue)
            .into_iter()
            .map(|parent| parent.key().to_owned())
            .collect();
        let alone;
        let found = (dependents.found_in(self))
            .then(|| dependents.of(issue))
            .flatten();
        let dependents = match found {
            Some(found) => found,
            None => {
                alone = self.dependents_of([issue]);
                alone.of(issue).unwrap_or_default()
            }
        };
        let blocked = !self.is_done(issue) && blocked == BlockedState::Blocked;
        Detail {
            id: issue.key().to_owned(),
            uid: issue.uid(),
            fields,
            labels: issue.labels().iter().cloned().collect(),
            parents,
            dependencies: self.dependencies_shown(issue),
            unresolved_dependencies: unresolved(issue),
            dependents: dependents_shown(dependents),
            comments: self.comments(hydrated),
            blocked,
            origin: issue.origin(),
            where_: issue.where_().filter(|place| place.truthy()).cloned(),
            closed_on: issue
                .closed_on()
                .filter(|place| place.truthy())
                .map(|place| ClosedOn {
                    place: place.clone(),
                    merged: None,
                }),
            claim: issue.claim().map(ClaimView::from_claim),
            provisional_claims: issue.provisional_claims().to_vec(),
            lost_claims: issue.lost_claims().to_vec(),
            stale: issue.stale().to_vec(),
            unconfirmed: issue.unconfirmed().to_vec(),
            conflicts: self.conflicts(hydrated),
        }
    }

    pub fn comments(&self, issue: HydratedIssue<'_>) -> Vec<CommentView> {
        issue
            .as_issue()
            .comments()
            .iter()
            .map(shown_comment)
            .collect()
    }

    pub fn dependency_summary(&self, issue: &Issue) -> DependencySummary {
        let dependents = self.dependents_of([issue]);
        DependencySummary {
            dependencies: self.dependencies_shown(issue),
            dependents: dependents_shown(dependents.of(issue).unwrap_or_default()),
            unresolved_dependencies: unresolved(issue),
        }
    }

    fn dependencies_shown(&self, issue: &Issue) -> Vec<DependencyView> {
        issue
            .deps()
            .sorted_keys()
            .map(|edge| {
                let target = self.target(edge.to());
                DependencyView {
                    id: self.target_key(edge.to()).into_owned(),
                    title: Value::from(target.map_or("", Issue::title)),
                    status: Value::from(target.map_or("unknown", Issue::status)),
                    dependency_type: edge.kind().to_owned(),
                }
            })
            .collect()
    }

    pub fn line(&self, issue: &Issue) -> String {
        self.row(issue).to_string()
    }

    pub fn row(&self, issue: &Issue) -> Row {
        Row {
            icon: icon(issue.status()),
            status: issue.status().to_owned(),
            key: issue.key().to_owned(),
            priority: issue.priority().to_string(),
            kind: str_of(&field(issue, Field::IssueType)),
            title: str_of(&field(issue, Field::Title)),
            assignee: issue
                .get(Field::Assignee)
                .filter(|a| a.truthy())
                .map(str_of),
            branch: issue.where_branch(),
            disputed: disputed(self, issue),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockedState {
    Blocked,
    Free,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub icon: &'static str,
    pub status: String,
    pub key: String,
    pub priority: String,
    pub kind: String,
    pub title: String,
    pub assignee: Option<String>,
    pub branch: Option<String>,
    pub disputed: Vec<String>,
}

impl std::fmt::Display for Row {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Row {
            icon,
            key,
            priority,
            kind,
            title,
            ..
        } = self;
        write!(out, "{icon} {key} [P{priority}] [{kind}] - {title}")?;
        if let Some(who) = &self.assignee {
            write!(out, " @{who}")?;
        }
        if let Some(branch) = &self.branch {
            write!(out, " ({branch})")?;
        }
        if !self.disputed.is_empty() {
            write!(out, " ⚠ conflict: {}", self.disputed.join(", "))?;
        }
        Ok(())
    }
}

fn dependents_shown(dependents: &[(&Issue, &str)]) -> Vec<DependencyView> {
    dependents
        .iter()
        .map(|(other, kind)| DependencyView {
            id: other.key().to_owned(),
            title: field(other, Field::Title),
            status: field(other, Field::Status),
            dependency_type: (*kind).to_owned(),
        })
        .collect()
}

fn unresolved(issue: &Issue) -> Vec<UnresolvedDependency> {
    let unresolved: std::collections::BTreeSet<(String, String)> = issue
        .dangling()
        .iter()
        .map(|dep| (dep.depends_on_id().to_owned(), dep.kind().to_owned()))
        .collect();
    unresolved
        .into_iter()
        .map(|(id, dependency_type)| UnresolvedDependency {
            id,
            dependency_type,
        })
        .collect()
}

fn shown_comment(comment: &Comment) -> CommentView {
    let members = comment.to_value();
    let get = |key: &str| members.get(key).cloned().unwrap_or(Value::Null);
    let legacy = get("legacy_id");
    CommentView {
        id: if legacy == Value::Null {
            get("uid")
        } else {
            legacy
        },
        author: get("author"),
        text: get("text"),
        created_at: get("created_at"),
        branch: members.get("where").and_then(branch_value).cloned(),
    }
}
