use std::sync::Arc;

use crate::event::Field;
use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::query::Alternative;
use crate::state::{Claim, LostClaim, Provisional, Stale, Unconfirmed};
use crate::text::str_of;
use crate::time::event_time;

#[derive(Clone, Debug, PartialEq)]
pub struct Brief {
    pub id: String,
    pub uid: EventId,
    pub title: Value,
    pub status: Value,
    pub priority: Value,
    pub issue_type: Value,
    pub assignee: Option<Value>,
    pub labels: Vec<String>,
    pub branch: Option<Value>,
    pub conflicted: Vec<String>,
    pub created_at: Value,
    pub updated_at: Value,
}

impl Brief {
    pub const FIELD_NAMES: &'static [&'static str] = &[
        "id",
        "uid",
        "title",
        "status",
        "priority",
        "issue_type",
        "assignee",
        "labels",
        "branch",
        "conflicted",
        "created_at",
        "updated_at",
    ];

    pub fn title_text(&self) -> String {
        str_of(&self.title)
    }

    pub fn into_fields(self) -> Fields {
        Fields::new()
            .with("id", self.id)
            .with("uid", self.uid.to_string())
            .with("title", self.title)
            .with("status", self.status)
            .with("priority", self.priority)
            .with("issue_type", self.issue_type)
            .with_some("assignee", self.assignee)
            .with_non_empty("labels", self.labels)
            .with_some("branch", self.branch)
            .with_non_empty("conflicted", self.conflicted)
            .with("created_at", self.created_at)
            .with("updated_at", self.updated_at)
    }

    pub fn into_object(self) -> Object {
        self.into_fields().into_object()
    }
}

impl From<Brief> for Object {
    fn from(brief: Brief) -> Object {
        brief.into_object()
    }
}

impl From<Brief> for Value {
    fn from(brief: Brief) -> Value {
        brief.into_fields().into_value()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merged {
    Yes,
    No,
    Unknown,
}

impl From<Merged> for Value {
    fn from(merged: Merged) -> Value {
        match merged {
            Merged::Yes => Value::Bool(true),
            Merged::No => Value::Bool(false),
            Merged::Unknown => Value::from("unknown"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DependencyView {
    pub id: String,
    pub title: Value,
    pub status: Value,
    pub dependency_type: String,
}

impl DependencyView {
    pub fn into_object(self) -> Object {
        Fields::new()
            .with("id", self.id)
            .with("title", self.title)
            .with("status", self.status)
            .with("dependency_type", self.dependency_type)
            .into_object()
    }
}

impl From<DependencyView> for Value {
    fn from(dep: DependencyView) -> Value {
        Value::from(dep.into_object())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedDependency {
    pub id: String,
    pub dependency_type: String,
}

impl UnresolvedDependency {
    pub fn into_object(self) -> Object {
        Fields::new()
            .with("id", self.id)
            .with("dependency_type", self.dependency_type)
            .into_object()
    }
}

impl From<UnresolvedDependency> for Value {
    fn from(dep: UnresolvedDependency) -> Value {
        Value::from(dep.into_object())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommentView {
    pub id: Value,
    pub author: Value,
    pub text: Value,
    pub created_at: Value,
    pub branch: Option<Value>,
}

impl CommentView {
    pub fn into_object(self) -> Object {
        Fields::new()
            .with("id", self.id)
            .with("author", self.author)
            .with("text", self.text)
            .with("created_at", self.created_at)
            .with_some("branch", self.branch)
            .into_object()
    }
}

impl From<CommentView> for Value {
    fn from(comment: CommentView) -> Value {
        Value::from(comment.into_object())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DependencySummary {
    pub dependencies: Vec<DependencyView>,
    pub dependents: Vec<DependencyView>,
    pub unresolved_dependencies: Vec<UnresolvedDependency>,
}

impl DependencySummary {
    pub fn into_object(self) -> Object {
        Fields::new()
            .with("dependencies", self.dependencies)
            .with("dependents", self.dependents)
            .with_non_empty("unresolved_dependencies", self.unresolved_dependencies)
            .into_object()
    }
}

impl From<DependencySummary> for Object {
    fn from(summary: DependencySummary) -> Object {
        summary.into_object()
    }
}

impl From<DependencySummary> for Value {
    fn from(summary: DependencySummary) -> Value {
        Value::from(summary.into_object())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimView {
    pub id: EventId,
    pub owner: Arc<str>,
    pub machine: Arc<str>,
    pub agent: Option<Arc<str>>,
    pub thread: Option<Arc<str>>,
    pub generation: Int,
    pub mode: Arc<str>,
    pub where_: Option<Arc<Value>>,
}

impl ClaimView {
    pub fn from_claim(claim: &Claim) -> ClaimView {
        ClaimView {
            id: claim.id,
            owner: Arc::clone(&claim.owner),
            machine: Arc::clone(&claim.machine),
            agent: claim.agent.clone(),
            thread: claim.thread.clone(),
            generation: claim.generation.clone(),
            mode: Arc::clone(&claim.mode),
            where_: claim.where_.clone(),
        }
    }

    pub fn since(&self) -> String {
        event_time(self.id.millis())
    }

    pub fn into_object(self) -> Object {
        let since = self.since();
        Fields::new()
            .with("id", self.id.to_string())
            .with("owner", &*self.owner)
            .with("machine", &*self.machine)
            .with("agent", self.agent.as_deref())
            .with("thread", self.thread.as_deref())
            .with("generation", self.generation)
            .with("since", since)
            .with("mode", &*self.mode)
            .with_some("where", self.where_.map(Arc::unwrap_or_clone))
            .into_object()
    }
}

impl From<ClaimView> for Value {
    fn from(claim: ClaimView) -> Value {
        Value::from(claim.into_object())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClosedOn {
    pub place: Value,
    pub merged: Option<Merged>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Detail {
    pub id: String,
    pub uid: EventId,
    pub fields: Vec<(Field, Value)>,
    pub labels: Vec<String>,
    pub parents: Vec<String>,
    pub dependencies: Vec<DependencyView>,
    pub unresolved_dependencies: Vec<UnresolvedDependency>,
    pub dependents: Vec<DependencyView>,
    pub comments: Vec<CommentView>,
    pub blocked: bool,
    pub origin: Object,
    pub where_: Option<Value>,
    pub closed_on: Option<ClosedOn>,
    pub claim: Option<ClaimView>,
    pub provisional_claims: Vec<Provisional>,
    pub lost_claims: Vec<LostClaim>,
    pub stale: Vec<Stale>,
    pub unconfirmed: Vec<Unconfirmed>,
    pub conflicts: Vec<(Field, Vec<Alternative>)>,
}

impl Detail {
    pub const FIELD_NAMES: &'static [&'static str] = &[
        "id",
        "uid",
        Field::Title.name(),
        Field::Description.name(),
        Field::Design.name(),
        Field::AcceptanceCriteria.name(),
        Field::Notes.name(),
        Field::Status.name(),
        Field::Priority.name(),
        Field::IssueType.name(),
        Field::Assignee.name(),
        Field::EstimatedMinutes.name(),
        Field::CreatedAt.name(),
        Field::CreatedBy.name(),
        Field::UpdatedAt.name(),
        Field::ClosedAt.name(),
        Field::CloseReason.name(),
        Field::ExternalRef.name(),
        "labels",
        "parent",
        "parents",
        "dependencies",
        "unresolved_dependencies",
        "dependents",
        "comments",
        "blocked",
        "origin",
        "where",
        "closed_on",
        "merged",
        "claim",
        "provisional_claims",
        "lost_claims",
        "stale",
        "unconfirmed",
        "conflicts",
    ];

    pub fn field(&self, name: Field) -> Option<&Value> {
        self.fields
            .iter()
            .find(|(field, _)| *field == name)
            .map(|(_, value)| value)
    }

    pub fn title_text(&self) -> String {
        self.field(Field::Title).map(str_of).unwrap_or_default()
    }

    pub fn into_fields(self) -> Fields {
        let mut out = Fields::new()
            .with("id", self.id)
            .with("uid", self.uid.to_string());
        for (name, value) in self.fields {
            out.set(name.name(), value);
        }
        out.set_non_empty("labels", self.labels);
        if self.parents.len() > 1 {
            let first = self.parents[0].clone();
            out.set("parent", first).set("parents", self.parents);
        } else if let Some(first) = self.parents.into_iter().next() {
            out.set("parent", first);
        }
        out.set("dependencies", self.dependencies)
            .set_non_empty("unresolved_dependencies", self.unresolved_dependencies)
            .set("dependents", self.dependents)
            .set("comments", self.comments)
            .set("blocked", self.blocked)
            .set("origin", self.origin)
            .set_some("where", self.where_);
        if let Some(closed) = self.closed_on {
            out.set("closed_on", closed.place);
            out.set_some("merged", closed.merged);
        }
        out.set_some("claim", self.claim)
            .set_non_empty("provisional_claims", self.provisional_claims)
            .set_non_empty("lost_claims", self.lost_claims)
            .set_non_empty("stale", self.stale)
            .set_non_empty("unconfirmed", self.unconfirmed);
        if !self.conflicts.is_empty() {
            let conflicts: Object = (self.conflicts.into_iter())
                .map(|(field, alternatives)| (field.name().to_owned(), Value::from(alternatives)))
                .collect();
            out.set("conflicts", conflicts);
        }
        out
    }

    pub fn into_object(self) -> Object {
        self.into_fields().into_object()
    }
}

impl From<Detail> for Object {
    fn from(detail: Detail) -> Object {
        detail.into_object()
    }
}

impl From<Detail> for Value {
    fn from(detail: Detail) -> Value {
        detail.into_fields().into_value()
    }
}

#[cfg(test)]
mod tests;
