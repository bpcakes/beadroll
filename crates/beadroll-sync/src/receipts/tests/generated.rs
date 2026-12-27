//! Journals of two replicas in which it is known what an actor did last, and then damaged.

use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::Value;
use beadroll_test_support::events::{Event, id, ordered_id, writer_id};
use beadroll_test_support::json;

use super::super::{Order, Place};
use crate::testing::tape::{Tape, shrink};

const OURS: &str = "aaaa0005";
const JOURNALS: u64 = 20_000;

/// What the journal of a replica says of an event.
#[derive(Clone, Debug)]
struct Record {
    id: String,
    causes: Vec<String>,
    actor: usize,
    /// The replica that it names.
    written_by: &'static str,
    found_in: &'static str,
    attempt: Option<String>,
    conflicting: bool,
}

struct World {
    tape: Tape,
    theirs: &'static str,
    minted: u64,
    /// Every event written so far, in the order in which that happened.
    written: Vec<String>,
    records: Vec<Record>,
    accepted: BTreeSet<EventId>,
    /// The first event of each command of the first actor on our replica, and if it is an attempt.
    commands: Vec<(String, bool)>,
    sound: bool,
    trace: Vec<String>,
}

impl World {
    fn new(mut tape: Tape) -> Self {
        let theirs = ["aaaa0001", "aaaa0009"][tape.below(2)];
        Self {
            tape,
            theirs,
            minted: 0,
            written: Vec::new(),
            records: Vec::new(),
            accepted: BTreeSet::new(),
            commands: Vec::new(),
            sound: true,
            trace: Vec::new(),
        }
    }

    fn mint(&mut self) -> String {
        self.minted += 1;
        // Clocks go back, so names tell no order.
        match self.tape.once_in(3) {
            true => ordered_id(1_000 - self.minted),
            false => ordered_id(1_000 + self.minted),
        }
    }

    /// Writes one or two events on all that there is, or without knowing of the last command.
    fn write(&mut self) {
        let mut known = self.written.clone();
        if self.tape.once_in(6) && !known.is_empty() {
            let unknown = self.tape.below(known.len());
            known.truncate(unknown);
            self.sound = false;
        }
        let (actor, found_in) = match self.tape.below(6) {
            0..=3 => (0, OURS),
            4 => (1, OURS),
            _ => (self.tape.below(2), self.theirs),
        };
        let mut first = self.mint();
        let (here, there): (Vec<&Record>, Vec<&Record>) =
            (self.records.iter()).partition(|record| record.found_in == found_in);
        let is_free = |id: &String| here.iter().all(|record| record.id != *id);
        let others = there.iter().map(|record| record.id.clone());
        let others: Vec<String> = others.filter(is_free).collect();
        // Another replica has something else under the same id.
        if self.tape.once_in(12)
            && let Some(taken) = self.one_of(&others)
        {
            self.sound = false;
            first = taken;
        }
        let is_attempt = self.tape.below(3) > 0;
        let mut ids = vec![first.clone()];
        if is_attempt && self.tape.once_in(3) {
            ids.push(self.mint());
        }
        let mut causes: Vec<String> = known.last().cloned().into_iter().collect();
        for id in ids {
            self.trace.push(format!(
                "{id} by t{actor} in {found_in}, attempt: {is_attempt}, knows {causes:?}"
            ));
            self.records.push(Record {
                id: id.clone(),
                causes: std::mem::replace(&mut causes, vec![id.clone()]),
                actor,
                written_by: found_in,
                found_in,
                attempt: is_attempt.then(|| first.clone()),
                conflicting: false,
            });
            self.written.push(id);
        }
        if found_in == OURS {
            if is_attempt {
                self.accepted.extend(EventId::parse(&first));
            }
            if actor == 0 {
                self.commands.push((first, is_attempt));
            }
        }
    }

    fn one_of(&mut self, from: &[String]) -> Option<String> {
        let at = self.tape.below(from.len().max(1));
        from.get(at).cloned()
    }

    /// Takes the contents of one of our attempt files away. Whatever else goes by the ids of its
    /// other events goes too: with nothing left to contradict it, nobody could tell.
    fn empty(&mut self, file: &str) {
        let in_file =
            |record: &Record| record.found_in == OURS && record.attempt.as_deref() == Some(file);
        let (inside, mut rest): (Vec<Record>, Vec<Record>) =
            self.records.drain(..).partition(in_file);
        let is_genuine = |record: &Record| record.written_by == OURS && !record.conflicting;
        let is_left = |id: &String| {
            let mut left = rest.iter().filter(|record| is_genuine(record));
            id == file || left.any(|record| record.id == *id)
        };
        let lost = inside.into_iter().map(|record| record.id);
        let lost: Vec<String> = lost.filter(|id| !is_left(id)).collect();
        rest.retain(|record| !lost.contains(&record.id));
        self.records = rest;
    }

    fn interleave_actor(&mut self) {
        let id = self.mint();
        let Some(later) = self.records.iter_mut().find(|r| {
            r.found_in == OURS
                && r.actor == 0
                && r.attempt.as_ref().is_some_and(|first| first != &r.id)
        }) else {
            return;
        };
        let causes = std::mem::replace(&mut later.causes, vec![id.clone()]);
        self.trace
            .push(format!("{id} by t1 between {causes:?} and {}", later.id));
        self.records.push(Record {
            id,
            causes,
            actor: 1,
            written_by: OURS,
            found_in: OURS,
            attempt: None,
            conflicting: false,
        });
    }

    fn damage(&mut self) {
        self.sound = false;
        let ours = |record: &&Record| record.found_in == OURS;
        let attempts: Vec<String> = (self.records.iter().filter(ours))
            .filter_map(|record| record.attempt.clone())
            .collect();
        let in_file = |record: &Record, file: &String| {
            record.found_in == OURS && record.attempt.as_ref() == Some(file)
        };
        match self.tape.below(7) {
            // An attempt that cannot be read.
            0 => {
                if let Some(file) = self.one_of(&attempts) {
                    self.trace.push(format!("{file} cannot be read"));
                    self.empty(&file);
                }
            }
            // One whose file has the contents of another.
            1 => {
                let files = (self.one_of(&attempts), self.one_of(&attempts));
                if let (Some(file), Some(other)) = files
                    && file != other
                {
                    self.trace
                        .push(format!("{file} has the contents of {other}"));
                    self.empty(&file);
                    let copied = self.records.iter().filter(|record| in_file(record, &other));
                    let copied: Vec<Record> = copied.cloned().collect();
                    let copied = copied.into_iter().map(|record| Record {
                        attempt: Some(file.clone()),
                        ..record
                    });
                    self.records.extend(copied);
                }
            }
            // Another record under the same id, in either journal.
            2 | 3 => {
                let known: Vec<String> = self.records.iter().map(|r| r.id.clone()).collect();
                let accepted = self.accepted.iter().map(ToString::to_string);
                let known: Vec<String> = known.into_iter().chain(accepted).collect();
                let Some(id) = self.one_of(&known) else {
                    return;
                };
                let all = self.written.clone();
                let causes = self.one_of(&all).filter(|cause| *cause != id);
                let found_in = [self.theirs, OURS][self.tape.below(2)];
                let conflicting = Record {
                    causes: causes.into_iter().collect(),
                    actor: self.tape.below(2),
                    written_by: [self.theirs, OURS][self.tape.below(2)],
                    found_in,
                    attempt: None,
                    conflicting: true,
                    id,
                };
                self.trace.push(format!("in conflict: {conflicting:?}"));
                let at = self.tape.below(self.records.len() + 1);
                self.records.insert(at, conflicting);
            }
            // A later event of an attempt again, in a file that goes by its id.
            4 => {
                let ours = self.records.iter().filter(|record| {
                    let is_first = record.attempt.as_ref() == Some(&record.id);
                    record.found_in == OURS && record.attempt.is_some() && !is_first
                });
                let later: Vec<Record> = ours.cloned().collect();
                let at = self.tape.below(later.len().max(1));
                if let Some(record) = later.get(at).cloned() {
                    self.trace.push(format!("in a file of its own: {record:?}"));
                    self.accepted.extend(EventId::parse(&record.id));
                    self.records.push(Record {
                        attempt: Some(record.id.clone()),
                        ..record
                    });
                }
            }
            5 => self.interleave_actor(),
            // The same record again, in a segment.
            _ => {
                let at = self.tape.below(self.records.len().max(1));
                if let Some(record) = self.records.get(at).cloned() {
                    let found_in = [self.theirs, OURS][self.tape.below(2)];
                    self.trace.push(format!("copied to {found_in}: {record:?}"));
                    self.records.push(Record {
                        attempt: None,
                        found_in,
                        ..record
                    });
                }
            }
        }
    }

    /// As a store reads it: the segments of all replicas, and then their attempts by name.
    fn journal(&self) -> Journal {
        let mut journal = Journal::new();
        for order in [JournalOrder::Sequenced, JournalOrder::Attempt] {
            for replica in [self.theirs.min(OURS), self.theirs.max(OURS)] {
                let found = self.records.iter().filter(|record| {
                    record.found_in == replica
                        && record.attempt.is_some() == (order == JournalOrder::Attempt)
                });
                let mut found: Vec<&Record> = found.collect();
                found.sort_by_key(|record| &record.attempt);
                for record in found {
                    let event = Event::new(&record.id, "comment").replica(record.written_by);
                    let event = event.actor(actor(record.actor)).issue(&id(1));
                    let event = event.deps(&record.causes).json();
                    let file = match &record.attempt {
                        Some(attempt) => format!("events/{replica}/claims/{attempt}.json"),
                        None => format!("events/{replica}/000001.jsonl"),
                    };
                    journal.add(event, replica, &file, order);
                }
            }
        }
        journal
    }
}

fn actor(n: usize) -> Value {
    json!({"agent": "codex", "thread": (format!("t{n}"))})
}

/// The wrong place that an attempt is given, if any.
fn wrong(tape: Tape) -> (Option<String>, Vec<u32>) {
    let mut world = World::new(tape);
    for _ in 0..2 + world.tape.below(5) {
        world.write();
    }
    for _ in 0..world.tape.below(4) {
        world.damage();
    }
    let mut journal = world.journal();
    let replica = writer_id(OURS);
    let (accepted, elsewhere) = (&world.accepted, BTreeSet::new());
    let order = Order::of(
        journal.settled_view(),
        replica,
        &actor(0),
        accepted,
        &elsewhere,
    );
    let last = world.commands.last().map(|(id, _)| id.clone());
    let mut found = None;
    for (attempt, _) in world.commands.iter().filter(|(_, is_attempt)| *is_attempt) {
        let place = order.place(EventId::parse(attempt).expect("a minted id"));
        let is_last = Some(attempt) == last.as_ref();
        let expected = if is_last {
            Place::Last
        } else {
            Place::Followed
        };
        if place != expected && (place != Place::Unknown || world.sound) {
            found = Some(format!(
                "{attempt} is taken for {place:?}, but is {expected:?}"
            ));
        }
    }
    let shown = found.map(|found| format!("{found}\n{}", world.trace.join("\n")));
    (shown, world.tape.into_choices())
}

#[test]
fn no_damage_to_the_journal_makes_an_order_that_is_not_true() {
    for seed in 1..=JOURNALS {
        let (found, choices) = wrong(Tape::seeded(seed));
        if found.is_some() {
            let choices = shrink(choices, |choices| {
                wrong(Tape::replayed(choices)).0.is_some()
            });
            let (found, _) = wrong(Tape::replayed(&choices));
            panic!("journal {seed}: {}", found.unwrap_or_default());
        }
    }
}
