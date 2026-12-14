use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, OnceLock};

use super::claim::{
    ActiveHolder, Claim, ClaimKind, Ended, EndedClaim, LostClaim, Provisional, ReleasedOffline,
    ReopenNote, Stale, Unconfirmed, place_branch,
};
use super::dangling::DanglingList;
use super::edges::{DepTags, Deps, Target};
use super::register::{Registers, StatusEntry};
use super::small::{IdSet, VecMap};
use super::texts::{Texts, is_text};
use super::tips::HolderWork;
use crate::event::Field;
use crate::id::EventId;
use crate::json::{Fields, Int, Object, Value};
use crate::op::IntegerField;
use crate::time::event_time;
use crate::work::{Work, tally};

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub(crate) uid: EventId,
    pub(crate) key: String,
    pub(crate) stamps: Stamps,
    pub(crate) reg: Registers,
    pub(crate) labels: LabelTags,
    pub(crate) dep_tags: DepTags,
    pub(crate) comments: Vec<Comment>,
    pub(crate) extra: Option<Box<Object>>,
    pub(crate) dangling: DanglingList,
    pub(crate) retracted: BTreeMap<(Target, Option<String>), IdSet>,
    pub(crate) claim: Option<Box<Claim>>,
    pub(crate) claim_generation: Int,
    pub(crate) claim_history: Vec<EndedClaim>,
    pub(crate) reopen_notes: BTreeMap<EventId, ReopenNote>,
    pub(crate) provisional_claims: Vec<Provisional>,
    pub(crate) released_offline: Vec<ReleasedOffline>,
    pub(crate) lost_claims: Vec<LostClaim>,
    pub(crate) stale: Vec<Stale>,
    pub(crate) unconfirmed: Vec<Unconfirmed>,
    pub(crate) origin: Origin,
    pub(crate) where_: Option<Arc<Value>>,
    pub(crate) closed_on: Option<Arc<Value>>,
    pub(crate) holder_work: HolderWork,
    pub(crate) texts: Texts,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stamps {
    pub(crate) created_at: Value,
    pub(crate) created_by: Value,
    pub(crate) updated_at: Value,
    pub(crate) own_closed_at: bool,
    pub(crate) own_close_reason: bool,
}

impl Stamps {
    pub(crate) fn own(&self, field: Field) -> bool {
        match field {
            Field::ClosedAt => self.own_closed_at,
            Field::CloseReason => self.own_close_reason,
            _ => false,
        }
    }

    pub(crate) fn wrote(&mut self, field: Field, source: Field) {
        let own = source == field;
        match field {
            Field::ClosedAt => self.own_closed_at = own,
            Field::CloseReason => self.own_close_reason = own,
            _ => {}
        }
    }
}

fn default(field: Field) -> Option<&'static Value> {
    static TITLE: LazyLock<Value> = LazyLock::new(|| Value::from(""));
    static PRIORITY: LazyLock<Value> = LazyLock::new(|| Value::from(2));
    static ISSUE_TYPE: LazyLock<Value> = LazyLock::new(|| Value::from("task"));
    match field {
        Field::Title => Some(&TITLE),
        Field::Priority => Some(&PRIORITY),
        Field::IssueType => Some(&ISSUE_TYPE),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Origin {
    pub(crate) machine: Arc<str>,
    pub(crate) actor: Option<Arc<Value>>,
    pub(crate) place: Option<Arc<Value>>,
}

#[derive(Clone)]
pub(crate) struct LabelTags {
    tags: VecMap<String, IdSet>,
    active: OnceLock<BTreeSet<String>>,
}

impl std::fmt::Debug for LabelTags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LabelTags").field(&self.tags).finish()
    }
}

impl PartialEq for LabelTags {
    fn eq(&self, other: &Self) -> bool {
        self.tags == other.tags
    }
}

impl LabelTags {
    pub(crate) fn new(tags: VecMap<String, IdSet>) -> Self {
        Self {
            tags,
            active: OnceLock::new(),
        }
    }

    pub(crate) fn tags(&self) -> &VecMap<String, IdSet> {
        &self.tags
    }

    pub(crate) fn tags_mut(&mut self) -> &mut VecMap<String, IdSet> {
        self.active.take();
        &mut self.tags
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        tally(Work::Relabel, 1 + self.tags.len());
        self.tags
            .iter()
            .filter(|(_, ids)| !ids.is_empty())
            .map(|(name, _)| name)
    }

    fn small_uncached(&self) -> bool {
        // Bound repeated scans when a filter tests many labels.
        self.tags.len() <= 8 && self.active.get().is_none()
    }

    fn active(&self) -> &BTreeSet<String> {
        self.active.get_or_init(|| self.names().cloned().collect())
    }
}

static NO_EXTRA: LazyLock<Object> = LazyLock::new(Object::new);

impl Issue {
    pub fn uid(&self) -> EventId {
        self.uid
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn field(&self, field: Field) -> Option<&Value> {
        match field {
            Field::CreatedAt => return Some(&self.stamps.created_at),
            Field::CreatedBy => return Some(&self.stamps.created_by),
            Field::UpdatedAt => return Some(&self.stamps.updated_at),
            Field::Status => return self.last_status().map(|entry| &entry.status),
            Field::ClosedAt if !self.stamps.own(field) => {
                return self
                    .last_status()
                    .and_then(|entry| entry.closed_at.as_ref());
            }
            Field::CloseReason if !self.stamps.own(field) => {
                return self
                    .last_status()
                    .and_then(|entry| entry.close_reason.as_ref());
            }
            _ => {}
        }
        let Some(register) = self.reg.values(field) else {
            return default(field);
        };
        let (id, value) = register.last()?;
        let created = *id == self.uid && (is_text(field) || register.len() == 1);
        (*value != Value::Null || created).then_some(value)
    }

    fn last_status(&self) -> Option<&StatusEntry> {
        self.reg.status()?.last().map(|(_, entry)| entry)
    }

    pub(crate) fn get(&self, field: Field) -> Option<&Value> {
        self.field(field).filter(|value| **value != Value::Null)
    }

    fn text(&self, field: Field) -> &str {
        self.get(field).and_then(Value::as_str).unwrap_or_default()
    }

    pub fn title(&self) -> &str {
        self.text(Field::Title)
    }

    pub fn status(&self) -> &str {
        self.text(Field::Status)
    }

    pub fn issue_type(&self) -> &str {
        self.text(Field::IssueType)
    }

    pub fn priority(&self) -> IntegerField {
        self.field(Field::Priority)
            .and_then(IntegerField::read)
            .unwrap_or_else(|| IntegerField::from(2))
    }

    pub(crate) fn registers(&self) -> &Registers {
        &self.reg
    }

    pub fn labels(&self) -> &BTreeSet<String> {
        self.labels.active()
    }

    pub fn has_label(&self, label: &str) -> bool {
        if self.labels.small_uncached() {
            self.labels.names().any(|name| name == label)
        } else {
            self.labels().contains(label)
        }
    }

    pub(crate) fn label_names(&self) -> Vec<String> {
        if !self.labels.small_uncached() {
            return self.labels().iter().cloned().collect();
        }
        let mut names = Vec::with_capacity(self.labels.tags.len());
        names.extend(self.labels.names().cloned());
        names.sort_unstable();
        names.dedup();
        names
    }

    pub fn deps(&self) -> Deps<'_> {
        Deps(self.dependency_tags())
    }

    pub(super) fn dependency_tags(&self) -> &DepTags {
        tally(Work::Edge, self.dep_tags.len());
        &self.dep_tags
    }

    #[cfg(test)]
    pub(crate) fn retracted(&self) -> &BTreeMap<(Target, Option<String>), IdSet> {
        &self.retracted
    }

    pub(crate) fn comments(&self) -> &[Comment] {
        &self.comments
    }

    pub(crate) fn extra(&self) -> &Object {
        self.extra.as_deref().unwrap_or(&NO_EXTRA)
    }

    pub(crate) fn extra_mut(&mut self) -> &mut Object {
        self.extra.get_or_insert_with(Box::default)
    }

    pub fn dangling(&self) -> &DanglingList {
        &self.dangling
    }

    pub fn claim(&self) -> Option<&Claim> {
        self.claim.as_deref()
    }

    pub fn claim_generation(&self) -> &Int {
        &self.claim_generation
    }

    pub(crate) fn claim_history(&self) -> &[EndedClaim] {
        &self.claim_history
    }

    pub(crate) fn released_offline(&self) -> &[ReleasedOffline] {
        &self.released_offline
    }

    pub(crate) fn reopen_reason(&self) -> Option<&ReopenNote> {
        let (win_id, _) = self.reg.status()?.last()?;
        self.reopen_notes.get(win_id)
    }

    pub(crate) fn reopen_note_for(&self, event: EventId) -> Option<&ReopenNote> {
        self.reopen_notes.get(&event)
    }

    pub fn last_ended(&self) -> Option<Ended> {
        match &self.texts {
            Texts::There(stored) => stored.ended.clone(),
            Texts::Here | Texts::Read(_) => self.claim_history.last().map(EndedClaim::ending),
        }
    }

    pub fn provisional_claims(&self) -> &[Provisional] {
        &self.provisional_claims
    }

    pub fn is_held(&self) -> bool {
        self.claim.is_some() || !self.provisional_claims.is_empty()
    }

    pub fn active_holders(&self) -> impl Iterator<Item = ActiveHolder<'_>> {
        let confirmed = self.claim.as_deref().map(|held| ActiveHolder {
            owner: &held.owner,
            where_: held.where_.as_deref(),
            kind: ClaimKind::Confirmed,
        });
        let provisional = self.provisional_claims.iter().map(|held| ActiveHolder {
            owner: &held.owner,
            where_: held.where_.as_deref(),
            kind: ClaimKind::Provisional,
        });
        confirmed.into_iter().chain(provisional)
    }

    pub fn where_branch(&self) -> Option<String> {
        place_branch(self.where_.as_deref())
    }

    pub(crate) fn lost_claims(&self) -> &[LostClaim] {
        &self.lost_claims
    }

    pub(crate) fn stale(&self) -> &[Stale] {
        &self.stale
    }

    pub(crate) fn ended(&mut self, ended: EndedClaim) {
        self.claim_history.push(ended);
        self.texts_changed();
    }

    pub(crate) fn note_reopen(&mut self, note: ReopenNote) {
        if self.reopen_notes.get(&note.event) != Some(&note) {
            self.reopen_notes.insert(note.event, note);
            self.texts_changed();
        }
    }

    pub(crate) fn released(&mut self, released: ReleasedOffline) {
        self.released_offline.push(released);
        self.texts_changed();
    }

    pub(crate) fn lost(&mut self, lost: LostClaim) {
        self.lost_claims.push(lost);
        self.texts_changed();
    }

    pub(crate) fn ignored(&mut self, stale: Stale) {
        self.stale.push(stale);
        self.texts_changed();
    }

    pub(crate) fn texts_changed(&mut self) {
        if let Texts::Read(_) = self.texts {
            self.texts = Texts::Here;
        }
    }

    pub fn unconfirmed(&self) -> &[Unconfirmed] {
        &self.unconfirmed
    }

    pub fn origin_machine(&self) -> &str {
        &self.origin.machine
    }

    pub(crate) fn origin(&self) -> Object {
        let Origin {
            machine,
            actor,
            place,
        } = &self.origin;
        let mut origin = Fields::new().with("machine", &**machine);
        for (name, value) in actor
            .as_deref()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            origin.set(name, value.clone());
        }
        origin.set_some("where", place.as_deref().cloned());
        origin.into_object()
    }

    pub fn where_(&self) -> Option<&Value> {
        self.where_.as_deref()
    }

    pub fn updated_at(&self) -> &str {
        self.stamps.updated_at.as_str().unwrap_or_default()
    }

    pub fn closed_on(&self) -> Option<&Value> {
        self.closed_on.as_deref()
    }

    pub fn texts(&self) -> &Texts {
        &self.texts
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Comment {
    Native {
        uid: EventId,
        seq: u64,
        author: Arc<str>,
        by: Option<Arc<str>>,
        text: String,
        where_: Option<Arc<Value>>,
    },
    Imported(Object),
}

impl Comment {
    pub fn to_value(&self) -> Object {
        match self {
            Comment::Native { .. } => {
                let mut out = Object::new();
                for key in Comment::NATIVE {
                    if let Some(value) = self.get(key) {
                        out.insert(key.into(), value);
                    }
                }
                out
            }
            Comment::Imported(members) => members.clone(),
        }
    }

    pub(crate) fn writer(&self) -> Option<&Arc<str>> {
        match self {
            Comment::Native { author, by, .. } => Some(by.as_ref().unwrap_or(author)),
            Comment::Imported(_) => None,
        }
    }

    pub(crate) fn uid(&self) -> Option<EventId> {
        match self {
            Comment::Native { uid, .. } => Some(*uid),
            Comment::Imported(_) => None,
        }
    }

    const NATIVE: [&'static str; 6] = ["uid", "seq", "author", "text", "created_at", "where"];

    pub fn get(&self, key: &str) -> Option<Value> {
        let (uid, seq, author, text, where_) = match self {
            Comment::Native {
                uid,
                seq,
                author,
                text,
                where_,
                ..
            } => (uid, seq, author, text, where_),
            Comment::Imported(members) => return members.get(key).cloned(),
        };
        match key {
            "uid" => Some(Value::from(uid.to_string())),
            "seq" => Some(Value::Int(Int::from(
                i64::try_from(*seq).unwrap_or(i64::MAX),
            ))),
            "author" => Some(Value::from(&**author)),
            "text" => Some(Value::from(text.as_str())),
            "created_at" => Some(Value::from(event_time(uid.millis()))),
            "where" => where_.as_ref().map(|place| Value::clone(place)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
