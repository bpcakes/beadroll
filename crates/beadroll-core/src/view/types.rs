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
    pub closed_on: Option<Value>,
    pub merged: Option<Merged>,
    pub claim: Option<ClaimView>,
    pub provisional_claims: Vec<Provisional>,
    pub lost_claims: Vec<LostClaim>,
    pub stale: Vec<Stale>,
    pub unconfirmed: Vec<Unconfirmed>,
    pub conflicts: Vec<(Field, Vec<Alternative>)>,
}

impl Detail {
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
        if let Some(place) = self.closed_on {
            out.set("closed_on", place);
            out.set_some("merged", self.merged);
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
mod tests {
    use super::*;

    #[test]
    fn claim_view_matches_claim_json_without_previous_assignee() {
        let claim = Claim {
            id: EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0001),
            owner: Arc::from("codex:thr@aa000001"),
            machine: Arc::from("aa000001"),
            agent: Some(Arc::from("codex")),
            thread: Some(Arc::from("thr")),
            generation: Int::from(2_i64),
            mode: Arc::from("online"),
            where_: Some(Arc::new(Fields::new().with("branch", "main").into_value())),
            assignee_before: Value::from("previous-assignee"),
        };
        let shown = ClaimView::from_claim(&claim).into_object();
        assert_eq!(shown, claim.to_value());
        assert!(!shown.contains_key("assignee_before"));
    }

    #[test]
    fn brief_and_detail_serialize_canonical_lowercase_uid_alongside_id() {
        let uid = EventId::parse("01950000-0001-7000-8000-0000000000ab").unwrap();
        let brief = Brief {
            id: "ex-1".to_owned(),
            uid,
            title: Value::from("Title"),
            status: Value::from("open"),
            priority: Value::from(2),
            issue_type: Value::from("task"),
            assignee: None,
            labels: Vec::new(),
            branch: None,
            conflicted: Vec::new(),
            created_at: Value::from("2026-01-01T00:00:00Z"),
            updated_at: Value::from("2026-01-01T00:00:00Z"),
        }
        .into_object();
        let brief_keys: Vec<&str> = brief.keys().map(String::as_str).collect();
        assert_eq!(&brief_keys[..2], ["id", "uid"]);
        assert_eq!(brief.get("id"), Some(&Value::from("ex-1")));
        assert_eq!(
            brief.get("uid"),
            Some(&Value::from("01950000-0001-7000-8000-0000000000ab"))
        );

        let detail = Detail {
            id: "ex-1".to_owned(),
            uid,
            fields: vec![(Field::Title, Value::from("Title"))],
            labels: Vec::new(),
            parents: Vec::new(),
            dependencies: Vec::new(),
            unresolved_dependencies: Vec::new(),
            dependents: Vec::new(),
            comments: Vec::new(),
            blocked: false,
            origin: Object::new(),
            where_: None,
            closed_on: None,
            merged: None,
            claim: None,
            provisional_claims: Vec::new(),
            lost_claims: Vec::new(),
            stale: Vec::new(),
            unconfirmed: Vec::new(),
            conflicts: Vec::new(),
        }
        .into_object();
        let detail_keys: Vec<&str> = detail.keys().map(String::as_str).collect();
        assert_eq!(&detail_keys[..2], ["id", "uid"]);
        assert_eq!(detail.get("id"), Some(&Value::from("ex-1")));
        assert_eq!(
            detail.get("uid"),
            Some(&Value::from("01950000-0001-7000-8000-0000000000ab"))
        );
    }
}
