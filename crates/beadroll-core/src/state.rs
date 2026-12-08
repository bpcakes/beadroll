#[cfg(test)]
pub(crate) mod asked;
mod awaiting;
mod capabilities;
mod claim;
pub(crate) mod dangling;
mod edges;
mod hydrated;
mod issue;
mod issues;
mod register;
mod runs;
mod seen;
mod small;
mod texts;
mod tips;

use indexmap::IndexMap;

use crate::event::PARENT_CHILD;
use crate::id::EventId;
use crate::journal::{Event, Journal};
use crate::json::{Fields, Object, Value};
use crate::key;
use crate::op::OpName;
#[cfg(test)]
use crate::state::asked::KeyClaim;
use crate::text::str_of;
use crate::work::{Work, tally};

#[cfg(test)]
pub(crate) use awaiting::AwaitedEntry;
pub(crate) use awaiting::{Awaiting, named as awaited};
pub use capabilities::{FullKnowledge, HydratedState, KnowledgeScope, MissingTexts};
pub use claim::{
    Claim, ClaimEnding, Ended, EndedClaim, LostClaim, Provisional, Stale, Unconfirmed,
};
pub use dangling::{Dangling, DanglingIter, DanglingList};
pub use edges::{DepTags, Deps, Edge, Meta, Target, TargetText};
pub use hydrated::HydratedIssue;
pub use issue::{Comment, Issue};
pub(crate) use issue::{Origin, Stamps};
pub(crate) use issues::Issues;
pub use register::{Register, RegisterIds, Registers, StatusEntry, ValueField};
pub(crate) use runs::Runs;
#[cfg(test)]
pub(crate) use runs::used;
pub(crate) use seen::{Arena, ChainId, ChainPos, EventIndex, Knowledge, Place, raise, reached};
pub(crate) use small::IdSet;
pub use small::{IdMap, VecMap};
pub use texts::{ContentSum, Stored, TextPlace, Texts, TextsGeneration, is_text};
pub use tips::Tip;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Integrity {
    pub event: Option<EventId>,
    pub issue: Option<String>,
    pub problem: String,
    pub origin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rename {
    pub from: String,
    pub to: String,
    pub replica: String,
    pub uid: EventId,
}

impl Integrity {
    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("event", self.event.map(|id| id.to_string()))
            .with("issue", self.issue.as_deref())
            .with("problem", self.problem.as_str())
            .with_some("origin", self.origin.as_deref())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        Fields::new()
            .with("event", self.event.map(|id| id.to_string()))
            .with("issue", self.issue)
            .with("problem", self.problem)
            .with_some("origin", self.origin)
            .into_object()
    }
}

impl From<&Integrity> for Value {
    fn from(integrity: &Integrity) -> Value {
        Value::from(integrity.to_value())
    }
}

impl From<Integrity> for Value {
    fn from(integrity: Integrity) -> Value {
        Value::from(integrity.into_value())
    }
}

impl Rename {
    pub fn to_value(&self) -> Object {
        Fields::new()
            .with("from", self.from.as_str())
            .with("to", self.to.as_str())
            .with("replica", self.replica.as_str())
            .with("uid", self.uid.to_string())
            .into_object()
    }

    pub fn into_value(self) -> Object {
        Fields::new()
            .with("from", self.from)
            .with("to", self.to)
            .with("replica", self.replica)
            .with("uid", self.uid.to_string())
            .into_object()
    }
}

impl From<&Rename> for Value {
    fn from(rename: &Rename) -> Value {
        Value::from(rename.to_value())
    }
}

impl From<Rename> for Value {
    fn from(rename: Rename) -> Value {
        Value::from(rename.into_value())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("cannot derive a free key from {key}")]
pub struct KeySpace {
    pub key: String,
}

pub type Keys = IndexMap<String, EventId>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThreadKey {
    pub machine: String,
    pub agent: Option<String>,
    pub thread: Option<String>,
}

#[derive(Clone, Debug)]
pub struct State {
    pub(crate) knowledge: Knowledge,
    pub(crate) knowledge_scope: KnowledgeScope,
    pub(crate) prefix: Option<Value>,
    pub(crate) name: Option<Value>,
    pub(crate) issues: Issues,
    pub(crate) by_key: IndexMap<String, EventId>,
    pub(crate) renames: Vec<Rename>,
    pub(crate) integrity: Vec<Integrity>,
    pub(crate) pending: Vec<EventId>,
    pub(crate) orphans: u64,
    pub(crate) comment_count: u64,
    pub(crate) last_by_thread: IndexMap<ThreadKey, EventId>,
    pub(crate) children: std::collections::HashMap<EventId, Vec<EventId>>,
    pub(crate) blocking_dependents: std::collections::HashMap<EventId, Vec<EventId>>,
    pub(crate) awaiting: Awaiting,
    pub(crate) runs: Runs,
    pub(crate) texts_file: Option<TextsGeneration>,
    pub(crate) unconfirmed_issues: std::collections::BTreeSet<EventId>,
}

impl State {
    pub(crate) fn new(knowledge: Knowledge) -> State {
        State {
            knowledge,
            knowledge_scope: KnowledgeScope::Summary,
            prefix: None,
            name: None,
            issues: Issues::default(),
            by_key: IndexMap::new(),
            renames: Vec::new(),
            integrity: Vec::new(),
            pending: Vec::new(),
            orphans: 0,
            comment_count: 0,
            last_by_thread: IndexMap::new(),
            children: std::collections::HashMap::new(),
            blocking_dependents: std::collections::HashMap::new(),
            awaiting: Awaiting::default(),
            runs: Runs::default(),
            texts_file: None,
            unconfirmed_issues: std::collections::BTreeSet::new(),
        }
    }

    pub fn texts_file(&self) -> Option<TextsGeneration> {
        self.texts_file
    }

    pub fn set_texts_file(&mut self, file: Option<TextsGeneration>) {
        self.texts_file = file;
    }

    pub(crate) fn holds(&self, event: EventId) -> bool {
        self.knowledge.events.contains_key(&event)
    }

    pub(crate) fn events(&self) -> impl Iterator<Item = EventId> {
        self.knowledge.events.keys().copied()
    }

    pub fn prefix(&self) -> Option<&Value> {
        self.prefix.as_ref()
    }

    pub fn key_prefix(&self) -> String {
        str_of(self.prefix.as_ref().unwrap_or(&Value::Null))
    }

    pub fn name(&self) -> Option<&Value> {
        self.name.as_ref()
    }

    pub fn issues(&self) -> impl Iterator<Item = &Issue> {
        self.issues.values().map(|issue| &**issue)
    }

    pub fn issue(&self, uid: EventId) -> Option<&Issue> {
        self.issues.get(&uid).map(|issue| &**issue)
    }

    pub fn issue_named(&self, uid: &str) -> Option<&Issue> {
        EventId::parse(uid).and_then(|uid| self.issue(uid))
    }

    pub fn target(&self, to: &Target) -> Option<&Issue> {
        to.id().and_then(|uid| self.issue(uid))
    }

    pub fn issues_by_key(&self) -> Vec<&Issue> {
        let mut issues: Vec<&Issue> = self.issues().collect();
        issues.sort_by(|a, b| a.key().cmp(b.key()));
        issues
    }

    pub fn into_keys(self) -> (Keys, Vec<Rename>) {
        (self.by_key, self.renames)
    }

    pub fn keys(&self) -> &IndexMap<String, EventId> {
        &self.by_key
    }

    pub fn renames(&self) -> &[Rename] {
        &self.renames
    }

    pub fn integrity(&self) -> &[Integrity] {
        &self.integrity
    }

    pub fn pending(&self) -> &[EventId] {
        &self.pending
    }

    #[cfg(test)]
    pub(crate) fn orphans(&self) -> u64 {
        self.orphans
    }

    #[cfg(test)]
    pub(crate) fn comment_count(&self) -> u64 {
        self.comment_count
    }

    pub fn last_by_thread(&self) -> &IndexMap<ThreadKey, EventId> {
        &self.last_by_thread
    }

    pub fn chain_breaks(&self) -> &IndexMap<String, Vec<usize>> {
        &self.knowledge.chain_breaks
    }

    pub(crate) fn saw(&self, event: EventId, other: EventId) -> bool {
        self.knowledge.saw(event, other)
    }

    pub fn resolve(&self, key: &str) -> Option<&Issue> {
        let uid = (self.by_key.get(key))
            .or_else(|| self.by_key.get(&format!("{}-{key}", self.key_prefix())))?;
        self.issue(*uid)
    }

    pub fn key_of<'a>(&'a self, uid: &'a str) -> &'a str {
        self.issue_named(uid).map_or(uid, Issue::key)
    }

    pub fn target_key(&self, to: &Target) -> std::borrow::Cow<'_, str> {
        match self.target(to) {
            Some(issue) => issue.key().into(),
            None => to.to_string().into(),
        }
    }

    pub(crate) fn who(&self, event: EventId) -> String {
        self.knowledge.who(event).unwrap_or_default()
    }

    pub fn claimed_keys(&self) -> std::collections::HashSet<&str> {
        let mut taken: std::collections::HashSet<&str> =
            self.by_key.keys().map(String::as_str).collect();
        for issue in self.issues.values() {
            taken.extend(issue.dangling.iter().map(awaited));
        }
        tally(Work::Key, taken.len());
        taken
    }

    pub(crate) fn free_key(&mut self, key: &str, uid: EventId) -> Result<String, KeySpace> {
        let free = match key::split_number(key) {
            Some((stem, digits)) => {
                let mut runs = std::mem::take(&mut self.runs);
                let free = runs.free(stem, digits, |candidate| self.claims_key(candidate));
                self.runs = runs;
                Some(free)
            }
            None => key::free_key(key, &uid.to_string(), &|candidate| {
                self.claims_key(candidate)
            }),
        };
        #[cfg(test)]
        runs::agrees(self, key, uid, free.as_deref());
        free.ok_or_else(|| KeySpace {
            key: key.to_owned(),
        })
    }

    pub(crate) fn claims_key(&self, key: &str) -> bool {
        tally(Work::Key, 1);
        let claimed = self.by_key.contains_key(key) || self.awaiting.names(key);
        #[cfg(test)]
        asked::agrees(
            self,
            key,
            if claimed {
                KeyClaim::Claimed
            } else {
                KeyClaim::Free
            },
        );
        claimed
    }

    pub fn mint_key(&self, seed: &str, parent: Option<&Issue>) -> Result<String, key::MintError> {
        let taken = self.claimed_keys();
        let taken: Vec<&str> = taken.into_iter().collect();
        key::mint_key(&self.key_prefix(), seed, parent.map(Issue::key), &taken)
    }

    pub fn children(&self, uid: EventId) -> &[EventId] {
        let children = (self.children.get(&uid))
            .map(Vec::as_slice)
            .unwrap_or_default();
        tally(Work::Edge, children.len());
        children
    }

    pub fn blocking_dependents(&self, uid: EventId) -> &[EventId] {
        self.blocking_dependents
            .get(&uid)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn clear_unconfirmed(&mut self) {
        for uid in std::mem::take(&mut self.unconfirmed_issues) {
            if let Some(issue) = self.issues.get_mut(&uid) {
                issue.unconfirmed.clear();
            }
        }
    }

    pub fn add_unconfirmed(&mut self, event: &Value) -> bool {
        let Some(uid) = event
            .get("issue")
            .and_then(Value::as_str)
            .and_then(EventId::parse)
        else {
            return false;
        };
        let Some(id) = event
            .get("id")
            .and_then(Value::as_str)
            .and_then(EventId::parse)
        else {
            return false;
        };
        let Some(op) = event
            .get("op")
            .and_then(Value::as_str)
            .and_then(OpName::from_name)
        else {
            return false;
        };
        let Some(issue) = self.issues.get_mut(&uid) else {
            return false;
        };
        self.unconfirmed_issues.insert(uid);
        let replica = event
            .get("replica")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let actor = event.get("actor");
        issue.unconfirmed.push(Unconfirmed {
            event: id,
            op,
            by: actor_label(actor, replica),
            where_: event.get("where").filter(|place| place.truthy()).cloned(),
        });
        true
    }

    pub(crate) fn settle_awaiting(&mut self) {
        self.awaiting.settle(&mut self.issues);
    }

    pub(crate) fn index_children(&mut self) {
        let mut children: std::collections::HashMap<EventId, Vec<EventId>> =
            std::collections::HashMap::new();
        let mut blocking_dependents: std::collections::HashMap<EventId, Vec<EventId>> =
            std::collections::HashMap::new();
        tally(Work::Index, self.issues.len());
        for child in self.issues.values() {
            for edge in child.deps().keys() {
                if let Some(target) = edge.to().id() {
                    if edge.kind() == PARENT_CHILD {
                        children.entry(target).or_default().push(child.uid);
                    } else if crate::query::blocking(edge.kind()) {
                        blocking_dependents
                            .entry(target)
                            .or_default()
                            .push(child.uid);
                    }
                }
            }
        }
        self.children = children;
        self.blocking_dependents = blocking_dependents;
    }

    pub(crate) fn waits_for(&self, uid: EventId) -> Vec<EventId> {
        let Some(issue) = self.issues.get(&uid) else {
            return Vec::new();
        };
        let mut found: std::collections::BTreeSet<EventId> = issue
            .deps()
            .keys()
            .filter(|edge| crate::query::blocking(edge.kind()))
            .filter_map(|edge| edge.to().id().filter(|to| self.issues.contains_key(to)))
            .collect();
        found.extend(self.children(uid).iter().copied());
        found.into_iter().collect()
    }
}

pub(crate) fn actor_of(event: &Event) -> String {
    actor_label(event.actor(), event.replica())
}

pub fn actor_label(actor: Option<&Value>, replica: &str) -> String {
    let member = |key: &str| actor.and_then(|actor| actor.get(key));
    if let Some(name) = member("name").filter(|name| name.truthy()) {
        return str_of(name);
    }
    let push = |label: &mut String, value: &Value| match value {
        Value::Str(text) => label.push_str(text),
        other => label.push_str(&str_of(other)),
    };
    let mut label = String::with_capacity(24 + replica.len());
    match member("agent") {
        Some(agent) => push(&mut label, agent),
        None => label.push_str("human"),
    }
    if let Some(thread) = member("thread").filter(|thread| thread.truthy()) {
        label.push(':');
        push(&mut label, thread);
    }
    label.push('@');
    label.push_str(replica);
    label
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<State>();
    shareable::<Journal>();
};

#[cfg(test)]
mod tests;
