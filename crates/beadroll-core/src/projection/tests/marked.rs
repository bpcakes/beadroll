use std::collections::{BTreeMap, HashMap};

use super::super::codec::Writer;
use super::super::state_codec::write_issue;
use super::super::{Projection, Record, project};
use super::history;
use crate::id::EventId;
use crate::journal::Event;
use crate::json::{self, Value};
use crate::projection::tests::HistoryKind;
use crate::state::{ChainId, ChainPos, ContentSum, Issue, Knowledge, Place, TextPlace, Texts};

const ANEW: TextPlace = TextPlace {
    at: u64::MAX,
    len: u32::MAX,
    sum: ContentSum::from_bytes([0xff; 16]),
};

pub(super) fn record_of(issue: &Issue, knowledge: &Knowledge) -> Vec<u8> {
    let mut w = Writer::default();
    write_issue(&mut w, issue, ANEW, knowledge);
    w.finish()
}

#[derive(Clone, Debug)]
struct EventRecord {
    id: EventId,
    event: Event,
    place: Place,
    seen: Vec<(ChainId, ChainPos)>,
}

impl PartialEq for EventRecord {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.event.deps() == other.event.deps()
            && self.event.replica() == other.event.replica()
            && self.place == other.place
            && self.seen == other.seen
            && match (self.event.actor(), other.event.actor()) {
                (Some(a), Some(b)) => json::identical(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Records {
    issues: Vec<(EventId, Vec<u8>)>,
    marked: Vec<bool>,
    events: Vec<EventRecord>,
    renames: usize,
}

impl Records {
    pub(super) fn of(projection: &Projection) -> Records {
        let state = projection.state();
        let knowledge = &state.knowledge;
        Records {
            issues: (state.issues.values())
                .map(|issue| (issue.uid, record_of(issue, knowledge)))
                .collect(),
            marked: (0..state.issues.len())
                .map(|at| marked(projection, at))
                .collect(),
            events: (knowledge.events.iter().enumerate())
                .map(|(at, (&id, event))| EventRecord {
                    id,
                    event: event.clone(),
                    place: knowledge.ancestry.place(at),
                    seen: knowledge.ancestry.clock_entries(at),
                })
                .collect(),
            renames: state.renames.len(),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Changed {
    pub(super) issues: Vec<usize>,
    pub(super) moved: Option<usize>,
    pub(super) event: Option<usize>,
}

pub(super) fn changed(read: &Records, now: &Records) -> Changed {
    let mut out = Changed::default();
    for (at, (uid, record)) in read.issues.iter().enumerate() {
        match now.issues.get(at) {
            Some((still, now)) if still == uid => {
                if now != record {
                    out.issues.push(at);
                }
            }
            _ => {
                out.moved.get_or_insert(at);
            }
        }
    }
    out.event = (read.events.iter().enumerate())
        .find(|(at, record)| now.events.get(*at) != Some(record))
        .map(|(at, _)| at);
    out
}

pub(super) fn marked(projection: &Projection, at: usize) -> bool {
    projection.state.issues.changed(at)
}

#[derive(Debug, Default)]
pub(in super::super) struct Exercised {
    pub(super) checked: usize,
    pub(super) marks: usize,
    pub(super) changes: usize,
    pub(super) idle: usize,
    pub(super) by: BTreeMap<&'static str, usize>,
    pub(super) bound: usize,
    pub(super) created: usize,
    pub(super) renamed: usize,
    pub(super) placed: usize,
    pub(super) read_in: usize,
    pub(super) appended: usize,
}

impl Exercised {
    pub(super) fn add(&mut self, other: &Exercised) {
        self.checked += other.checked;
        self.marks += other.marks;
        self.changes += other.changes;
        self.idle += other.idle;
        for (what, n) in &other.by {
            *self.by.entry(what).or_default() += n;
        }
        self.bound += other.bound;
        self.created += other.created;
        self.renamed += other.renamed;
        self.placed += other.placed;
        self.read_in += other.read_in;
        self.appended += other.appended;
    }

    pub(super) fn enough(&self) {
        let by = |what: &str| self.by.get(what).copied().unwrap_or(0);
        assert!(
            self.checked > 5_000
                && self.marks > 15_000
                && self.idle * 100 <= self.marks
                && by("set") > 4_000
                && by("ownership") > 6_000
                && by("delete") > 500
                && by("comment") > 2_500
                && by("edge") > 3_500
                && by("label") > 2_500
                && self.bound > 30
                && self.created > 4_500
                && self.renamed > 2_000
                && self.placed > 7_000
                && self.read_in > 2_000
                && self.appended > 25_000,
            "{self:?}"
        );
    }
}

fn kind(op: &str) -> &'static str {
    match op {
        "set" => "set",
        "claim" | "release" | "close" | "reopen" => "ownership",
        "delete" => "delete",
        "comment" => "comment",
        "dep_add" | "dep_remove" => "edge",
        "label_add" | "label_remove" | "label_set" => "label",
        "create" => "create",
        _ => "other",
    }
}

pub(super) fn check(
    read: &Records,
    before: &Records,
    after: &Projection,
    records: &[Record],
    about: &[EventId],
    tally: &mut Exercised,
) {
    let now = Records::of(after);
    let since = changed(read, &now);
    assert_eq!(since.moved, None, "an issue read back moved");
    assert_eq!(since.event, None, "an event read back changed");
    for at in &since.issues {
        assert!(
            marked(after, *at),
            "issue {} changed and is not marked",
            read.issues[*at].0
        );
    }
    tally.checked += 1;
    let mut ops: HashMap<EventId, Vec<&'static str>> = HashMap::new();
    for record in records {
        let issue = (record.value.get("issue").and_then(Value::as_str)).and_then(EventId::parse);
        let op = record.value.get("op").and_then(Value::as_str);
        if let (Some(issue), Some(op)) = (issue, op) {
            ops.entry(issue).or_default().push(kind(op));
        }
    }
    let issues = after.state().issues.values().collect::<Vec<_>>();
    for (at, (uid, _)) in read.issues.iter().enumerate() {
        let newly = now.marked[at] && !before.marked[at];
        if newly {
            assert!(
                ops.contains_key(uid) || about.contains(uid),
                "issue {uid} marked, and nothing is about it"
            );
        }
        tally.marks += usize::from(newly);
        tally.idle += usize::from(now.marked[at] && now.issues[at] == read.issues[at]);
    }
    let this = changed(before, &now);
    tally.changes += (this.issues.iter())
        .filter(|at| **at < read.issues.len())
        .count();
    for at in this.issues {
        let Some((uid, _)) = read.issues.get(at) else {
            continue;
        };
        match ops.get(uid) {
            Some(kinds) => {
                for kind in kinds {
                    *tally.by.entry(kind).or_default() += 1;
                }
            }
            None => {
                assert!(
                    about.contains(uid),
                    "issue {uid} changed, and nothing is about it"
                );
                tally.bound += 1;
            }
        }
        tally.placed += usize::from(matches!(issues[at].texts, Texts::Here));
    }
    tally.created += now.issues.len() - before.issues.len();
    tally.renamed += usize::from(now.renames > before.renames);
    tally.read_in += (read.issues.iter().zip(&now.issues).zip(&issues))
        .filter(|((was, now), issue)| was == now && matches!(issue.texts, Texts::Read(_)))
        .count();
    tally.appended += now.events.len() - before.events.len();
}

pub(super) fn read_more(projection: &mut Projection, file: &[u8], coin: &mut super::Rng) {
    if !coin.chance(30) {
        return;
    }
    let there: Vec<EventId> = (projection.state().issues.values())
        .filter(|issue| matches!(issue.texts, Texts::There(_)))
        .map(|issue| issue.uid)
        .collect();
    let picked = (0..3).filter_map(|_| coin.pick(&there).copied()).collect();
    super::read_in(projection.state_mut(), file, Some(picked));
}

pub(super) fn ahead(
    projection: &mut Projection,
    file: &[u8],
    coin: &mut super::Rng,
    read: Option<&Records>,
) -> Option<Records> {
    read_more(projection, file, coin);
    read.map(|_| Records::of(projection))
}

pub(super) fn checked(
    read: Option<&Records>,
    ahead: Option<Records>,
    after: &Projection,
    records: &[Record],
    about: &[EventId],
    tally: &mut Exercised,
) {
    if let (Some(read), Some(ahead)) = (read, ahead) {
        check(read, &ahead, after, records, about, tally);
    }
}

fn read_back(seed: u64) -> Projection {
    let journal = super::super::journal_of(history(seed, 30, HistoryKind::Valid));
    let (encoded, _) = project(journal).unwrap().encode(0);
    Projection::decode(encoded).unwrap()
}

#[test]
fn an_issue_changed_moved_or_an_event_changed_is_seen() {
    let mut projection = read_back(7);
    let read = Records::of(&projection);
    assert_eq!(changed(&read, &read), Changed::default());
    let uid = *projection.state.issues.get_index(2).unwrap().0;
    let issue = projection.state.issues.get_mut(&uid).unwrap();
    issue.stamps.updated_at = Value::from("2026-10-17T00:00:00Z");
    let now = Records::of(&projection);
    assert_eq!(changed(&read, &now).issues, [2]);
    let mut placed = read_back(7);
    placed.state.issues.get_mut(&uid).unwrap().texts = Texts::Here;
    assert_eq!(changed(&read, &Records::of(&placed)).issues, [2]);
    let mut moved = read.clone();
    moved.issues.swap(0, 1);
    assert_eq!(changed(&read, &moved).moved, Some(0));
    let knowledge = &mut projection.state.knowledge;
    let (id, event) = knowledge.events.get_index_mut(4).unwrap();
    let deps = event.deps().into();
    *event = Event::applied(*id, deps, "elsewhere".into(), event.shared_actor().cloned());
    assert_eq!(changed(&read, &Records::of(&projection)).event, Some(4));
    let mut fewer = read.clone();
    fewer.events.pop();
    assert_eq!(changed(&read, &fewer).event, Some(read.events.len() - 1));
}

#[test]
fn a_change_only_in_the_sign_of_an_actor_number_is_seen() {
    let records = |number| {
        let mut projection = read_back(7);
        let events = &mut projection.state.knowledge.events;
        let (id, event) = events.get_index_mut(4).unwrap();
        let actor = json::Object::from([("number".into(), Value::Float(number))]);
        *event = Event::applied(
            *id,
            event.deps().into(),
            event.shared_replica().clone(),
            Some(Value::from(actor).into()),
        );
        Records::of(&projection)
    };
    assert_eq!(changed(&records(0.0), &records(-0.0)).event, Some(4));
}

#[test]
fn reading_texts_in_changes_no_record() {
    let journal = super::super::journal_of(history(7, 30, HistoryKind::Valid));
    let (encoded, _) = project(journal).unwrap().encode(0);
    let mut projection = Projection::decode(encoded.clone()).unwrap();
    let read = Records::of(&projection);
    super::read_in(projection.state_mut(), &encoded.texts, None);
    let issues = projection.state().issues.values();
    assert!(issues.clone().count() > 20);
    assert!(
        issues
            .into_iter()
            .all(|issue| matches!(issue.texts, Texts::Read(_)))
    );
    assert_eq!(
        changed(&read, &Records::of(&projection)),
        Changed::default()
    );
}
