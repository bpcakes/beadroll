mod dependents;
mod details;

use crate::event::{BLOCKS, EXPORT_FIELDS, Field};
use crate::json::{Object, Value};
use crate::query::Alternative;
use crate::state::{Comment, Edge, HydratedIssue, Issue, State};
use crate::text::str_of;

pub use dependents::Dependents;
pub use details::Details;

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

fn branch(place: Option<&Value>) -> Option<&Value> {
    place
        .and_then(|place| place.get("branch"))
        .filter(|branch| branch.truthy())
}

fn disputed(st: &State, issue: &Issue) -> Vec<String> {
    let mut names: Vec<String> = (st.disputed_fields(issue).into_iter())
        .map(|field| field.name().to_owned())
        .collect();
    names.sort();
    names
}

impl State {
    pub fn brief(&self, issue: &Issue) -> Object {
        let mut out = Object::new();
        out.insert("id".into(), Value::from(issue.key()));
        for name in [
            Field::Title,
            Field::Status,
            Field::Priority,
            Field::IssueType,
        ] {
            out.insert(name.name().into(), field(issue, name));
        }
        if let Some(assignee) = issue.get(Field::Assignee).filter(|a| a.truthy()) {
            out.insert("assignee".into(), assignee.clone());
        }
        if !issue.labels().is_empty() {
            out.insert(
                "labels".into(),
                issue
                    .labels()
                    .iter()
                    .map(|l| Value::from(l.as_str()))
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        if let Some(branch) = branch(issue.where_()) {
            out.insert("branch".into(), branch.clone());
        }
        let disputed = disputed(self, issue);
        if !disputed.is_empty() {
            out.insert(
                "conflicted".into(),
                disputed
                    .into_iter()
                    .map(Value::from)
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        out.insert("created_at".into(), field(issue, Field::CreatedAt));
        out.insert("updated_at".into(), field(issue, Field::UpdatedAt));
        out
    }

    pub fn detail(&self, issue: HydratedIssue<'_>) -> Object {
        self.detail_with(issue, &self.dependents_of([issue.as_issue()]))
    }

    pub fn detail_with(&self, issue: HydratedIssue<'_>, dependents: &Dependents<'_>) -> Object {
        self.detail_judged(
            issue,
            dependents,
            Value::Bool(self.is_blocked(issue.as_issue())),
        )
    }

    fn detail_judged(
        &self,
        hydrated: HydratedIssue<'_>,
        dependents: &Dependents<'_>,
        blocked: Value,
    ) -> Object {
        let issue = hydrated.as_issue();
        let mut out = Object::new();
        out.insert("id".into(), Value::from(issue.key()));
        for name in EXPORT_FIELDS {
            if let Some(value) = issue.get(name).filter(|value| **value != Value::from("")) {
                out.insert(name.name().into(), value.clone());
            }
        }
        if !issue.labels().is_empty() {
            out.insert(
                "labels".into(),
                texts(issue.labels().iter().map(String::as_str)),
            );
        }
        let parents = self.parents_of(issue);
        if let Some(first) = parents.first() {
            out.insert("parent".into(), Value::from(first.key()));
            if parents.len() > 1 {
                out.insert("parents".into(), texts(parents.iter().map(|p| p.key())));
            }
        }
        out.insert("dependencies".into(), self.dependencies_shown(issue));
        if !issue.dangling().is_empty() {
            out.insert("unresolved_dependencies".into(), unresolved(issue));
        }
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
        out.insert("dependents".into(), dependents_shown(dependents));
        let comments = issue
            .comments()
            .iter()
            .map(|comment| Value::from(shown_comment(comment)));
        out.insert("comments".into(), comments.collect::<Vec<_>>().into());
        let blocked = if self.is_done(issue) {
            Value::Bool(false)
        } else {
            blocked
        };
        out.insert("blocked".into(), blocked);
        out.insert("origin".into(), Value::from(issue.origin()));
        if let Some(place) = issue.where_().filter(|place| place.truthy()) {
            out.insert("where".into(), place.clone());
        }
        if let Some(place) = issue.closed_on().filter(|place| place.truthy()) {
            out.insert("closed_on".into(), place.clone());
        }
        if let Some(claim) = issue.claim() {
            out.insert("claim".into(), Value::from(claim.to_value()));
        }
        let objects = |items: Vec<Object>| items.into_iter().map(Value::from).collect::<Vec<_>>();
        let lists = [
            (
                "provisional_claims",
                objects(
                    issue
                        .provisional_claims()
                        .iter()
                        .map(|p| p.to_value())
                        .collect(),
                ),
            ),
            (
                "lost_claims",
                objects(issue.lost_claims().iter().map(|l| l.to_value()).collect()),
            ),
            (
                "stale",
                objects(issue.stale().iter().map(|s| s.to_value()).collect()),
            ),
            ("unconfirmed", issue.unconfirmed().to_vec()),
        ];
        for (name, items) in lists {
            if !items.is_empty() {
                out.insert(name.into(), items.into());
            }
        }
        let conflicts = self.conflicts(hydrated);
        if !conflicts.is_empty() {
            let conflicts = conflicts.into_iter().map(|(field, alternatives)| {
                let alternatives =
                    objects(alternatives.iter().map(Alternative::to_value).collect());
                (field.name().to_owned(), Value::from(alternatives))
            });
            out.insert(
                "conflicts".into(),
                Value::from(conflicts.collect::<Object>()),
            );
        }
        out
    }

    pub fn dependency_summary(&self, issue: &Issue) -> Object {
        let mut out = Object::new();
        out.insert("dependencies".into(), self.dependencies_shown(issue));
        let dependents = self.dependents_of([issue]);
        out.insert(
            "dependents".into(),
            dependents_shown(dependents.of(issue).unwrap_or_default()),
        );
        if !issue.dangling().is_empty() {
            out.insert("unresolved_dependencies".into(), unresolved(issue));
        }
        out
    }

    fn dependencies_shown(&self, issue: &Issue) -> Value {
        let mut edges: Vec<&Edge> = issue.deps().keys().collect();
        edges.sort();
        let dependencies = edges.iter().map(|edge| {
            let target = self.target(edge.to());
            let mut dep = Object::new();
            dep.insert("id".into(), Value::from(&*self.target_key(edge.to())));
            dep.insert("title".into(), Value::from(target.map_or("", Issue::title)));
            dep.insert(
                "status".into(),
                Value::from(target.map_or("unknown", Issue::status)),
            );
            dep.insert("dependency_type".into(), Value::from(edge.kind()));
            Value::from(dep)
        });
        dependencies.collect::<Vec<_>>().into()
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
            branch: branch(issue.where_()).map(str_of),
            disputed: disputed(self, issue),
        }
    }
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

fn dependents_shown(dependents: &[(&Issue, &str)]) -> Value {
    let dependents = dependents.iter().map(|(other, kind)| {
        let mut dep = Object::new();
        dep.insert("id".into(), Value::from(other.key()));
        dep.insert("title".into(), field(other, Field::Title));
        dep.insert("status".into(), field(other, Field::Status));
        dep.insert("dependency_type".into(), Value::from(*kind));
        Value::from(dep)
    });
    dependents.collect::<Vec<_>>().into()
}

fn texts<'a>(items: impl Iterator<Item = &'a str>) -> Value {
    Value::Array(items.map(Value::from).collect())
}

fn unresolved(issue: &Issue) -> Value {
    let unresolved: std::collections::BTreeSet<(String, String)> = issue
        .dangling()
        .iter()
        .map(|dep| {
            let key = dep.get("depends_on_id").map(str_of).unwrap_or_default();
            let kind = dep
                .get("type")
                .filter(|kind| kind.truthy())
                .map_or_else(|| BLOCKS.to_owned(), str_of);
            (key, kind)
        })
        .collect();
    let unresolved = unresolved.into_iter().map(|(key, kind)| {
        let mut dep = Object::new();
        dep.insert("id".into(), Value::from(key));
        dep.insert("dependency_type".into(), Value::from(kind));
        Value::from(dep)
    });
    unresolved.collect::<Vec<_>>().into()
}

fn shown_comment(comment: &Comment) -> Object {
    let members = comment.to_value();
    let get = |key: &str| members.get(key).cloned().unwrap_or(Value::Null);
    let legacy = get("legacy_id");
    let mut out = Object::new();
    out.insert(
        "id".into(),
        if legacy == Value::Null {
            get("uid")
        } else {
            legacy
        },
    );
    out.insert("author".into(), get("author"));
    out.insert("text".into(), get("text"));
    out.insert("created_at".into(), get("created_at"));
    if let Some(branch) = branch(members.get("where")) {
        out.insert("branch".into(), branch.clone());
    }
    out
}
