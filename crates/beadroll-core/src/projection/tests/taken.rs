use crate::projection::Appended;
use std::collections::BTreeMap;

use super::super::{Extended, Projection, Record, project, retained};
use super::awaiting::fnv;
use super::marked::{self, Records};
use super::{
    MACHINES, Rng, TextFile, World, WriteBack, answers_alike, edges, equal, flawed, load, owned,
    read_back, read_in, records, same, shown, whole,
};
use crate::journal::JournalOrder;
use crate::json::{Object, Value};
use crate::projection::tests::HistoryKind;
use crate::projection::tests::edges::AnswerCoverage;
use crate::replay::replay;

#[derive(Default, Debug)]
pub(super) struct Tally {
    pub(super) applied: usize,
    pub(super) deferred: usize,
    pub(super) longest: usize,
    pub(super) merged: usize,
    pub(super) closed: usize,
    pub(super) declined: Vec<u64>,
    pub(super) past: BTreeMap<&'static str, usize>,
    pub(super) brought: BTreeMap<&'static str, usize>,
    pub(super) uncompacted: usize,
    pub(super) unnamed: usize,
    pub(super) left: usize,
    pub(super) cut: usize,
    pub(super) answers: Vec<(u64, u64)>,
    pub(super) drawn: edges::drawn::Exercised,
    pub(super) owned: u64,
    pub(super) seen: owned::Seen,
    pub(super) marked: marked::Exercised,
}

impl Tally {
    fn read_back(&mut self, written: &Projection, read: &Projection, back: WriteBack) {
        let kept = retained(read.state(), &read.heads, &read.tails);
        let events = read.state.knowledge.events.keys();
        let unnamed = events.filter(|id| !kept.contains(*id)).count();
        match back {
            WriteBack::Uncompacted => {
                self.uncompacted += usize::from(unnamed > 0);
                self.unnamed = self.unnamed.max(unnamed);
            }
            WriteBack::Encoded => {
                self.left += usize::from(unnamed > 0);
                self.cut += usize::from(read.known() < written.known());
            }
            WriteBack::Compacted => assert_eq!(unnamed, 0),
        }
    }
}

pub(super) fn differential(seeds: impl IntoIterator<Item = u64>, flawed: HistoryKind) -> Tally {
    let mut tally = Tally {
        owned: owned::BASIS,
        ..Tally::default()
    };
    for seed in seeds {
        let mut world = World::of(20_261_012 + seed, flawed);
        let mut data = Object::new();
        data.insert("prefix".into(), Value::from("pr"));
        world.write(0, "init", None, data);
        let mut held: Vec<usize> = vec![0];
        let first = project(load(&world, &held)).unwrap();
        let mut tracks = WriteBack::EVERY.map(|back| (first.clone(), TextFile::new(), back, None));
        let mut stored = WriteBack::EVERY.map(|back| Stored::new(&first, back, seed));
        let mut answers = edges::START;
        let mut coin = Rng::new(seed);
        for n in 0..60 {
            let batch = world.next_batch();
            let reading_back = world.rng.chance(50);
            held.extend(&batch);
            let full = project(load(&world, &held)).unwrap();
            let replayed = replay(load(&world, &held)).unwrap();
            assert!(same(full.state(), &replayed));
            assert!(answers_alike(&full, &replayed), "seed {seed}");
            shown::agree(&load(&world, &held), full.state());
            answers = edges::fold(
                answers,
                full.state(),
                if n == 59 {
                    AnswerCoverage::EveryWay
                } else {
                    AnswerCoverage::Direct
                },
            );
            tally.drawn.count(full.state());
            for each in &mut stored {
                each.take(&world, &batch, &full, seed, &mut tally);
            }
            let local = batch.iter().all(|at| world.events[*at].machine == 0);
            let records = records(&world, &batch);
            let appended = Appended::from(records.clone());
            tracks = tracks.map(|(mut projection, mut file, back, mut held)| {
                let counted = back == WriteBack::Encoded;
                if reading_back {
                    let read = read_back(&projection, &mut file, back);
                    tally.read_back(&projection, &read, back);
                    held = Some(Records::of(&read));
                    projection = read;
                }
                let before = flawed::kinds(projection.state());
                let open = projection.extendable();
                tally.closed += usize::from(!open && counted);
                let about = projection.about(&appended);
                read_in(projection.state_mut(), &file, Some(about.clone()));
                let histories = owned::histories(projection.state(), &about);
                let ahead = marked::ahead(&mut projection, &file, &mut coin, held.as_ref());
                if counted {
                    for (kind, n) in flawed::kinds(full.state()) {
                        let new = n.saturating_sub(before.get(kind).copied().unwrap_or(0));
                        *tally.brought.entry(kind).or_default() += new;
                    }
                }
                let projection = match projection.extend(appended.clone()).unwrap() {
                    Extended::Applied(extended) => {
                        assert!(
                            equal(&whole(&extended, &file), &full),
                            "seed {seed}, {back:?}"
                        );
                        let marks = &mut tally.marked;
                        marked::checked(held.as_ref(), ahead, &extended, &records, &about, marks);
                        if counted {
                            for kind in before.into_keys() {
                                *tally.past.entry(kind).or_default() += 1;
                            }
                            tally.applied += 1;
                            tally.merged += usize::from(!local);
                            let added = owned::added(&histories, extended.state());
                            tally.seen.appended += usize::from(held.is_some() && added);
                        }
                        *extended
                    }
                    Extended::Replay => {
                        if counted && local && open && !world.takes_over(&batch) {
                            tally.declined.push(seed);
                        }
                        held = None;
                        full.clone()
                    }
                };
                (projection, file, back, held)
            });
        }
        tally.answers.push((seed, answers));
        tally.owned_alike(&world, &held, &mut tracks, seed);
    }
    tally
}

impl Tally {
    fn owned_alike(
        &mut self,
        world: &World,
        held: &[usize],
        tracks: &mut [(Projection, TextFile, WriteBack, Option<Records>)],
        seed: u64,
    ) {
        let state = replay(load(world, held)).unwrap();
        let said = owned::answers(&state);
        for (projection, file, back, _) in tracks {
            let read = whole(&read_back(projection, file, *back), file);
            assert!(
                owned::answers(read.state()) == said,
                "seed {seed}, {back:?}"
            );
        }
        self.owned = fnv(self.owned, said.as_bytes());
        self.seen.count(world, &state);
    }
}

struct Stored {
    projection: Projection,
    read: Records,
    file: TextFile,
    since: Vec<usize>,
    batches: usize,
    coin: Rng,
    back: WriteBack,
}

impl Stored {
    fn new(first: &Projection, back: WriteBack, seed: u64) -> Stored {
        let mut file = TextFile::new();
        let projection = read_back(first, &mut file, back);
        Stored {
            read: Records::of(&projection),
            projection,
            file,
            since: Vec::new(),
            batches: 0,
            coin: Rng::new(seed),
            back,
        }
    }

    fn take(
        &mut self,
        world: &World,
        batch: &[usize],
        full: &Projection,
        seed: u64,
        tally: &mut Tally,
    ) {
        self.since.extend(batch);
        self.batches += 1;
        let records = read_after(world, &self.since);
        let appended = Appended::from(records.clone());
        let about = self.projection.about(&appended);
        let mut extending = self.projection.clone();
        read_in(extending.state_mut(), &self.file, Some(about.clone()));
        let before = owned::histories(extending.state(), &about);
        let ahead = Records::of(&extending);
        let written = match extending.extend(appended).unwrap() {
            Extended::Applied(extended) => {
                assert!(
                    equal(&whole(&extended, &self.file), full),
                    "seed {seed}: {} batches at once",
                    self.batches
                );
                let marks = &mut tally.marked;
                marked::check(&self.read, &ahead, &extended, &records, &about, marks);
                if self.back == WriteBack::Encoded {
                    tally.seen.appended += usize::from(owned::added(&before, extended.state()));
                }
                if self.batches > 1 && self.back == WriteBack::Encoded {
                    tally.deferred += 1;
                    tally.longest = tally.longest.max(self.batches);
                }
                self.coin.chance(30).then_some(*extended)
            }
            Extended::Replay => Some(full.clone()),
        };
        if let Some(written) = written {
            self.projection = read_back(&written, &mut self.file, self.back);
            self.read = Records::of(&self.projection);
            tally.read_back(&written, &self.projection, self.back);
            (self.since, self.batches) = (Vec::new(), 0);
        }
    }
}

fn read_after(world: &World, since: &[usize]) -> Vec<Record> {
    let mut order: Vec<usize> = Vec::with_capacity(since.len());
    for folder in MACHINES {
        let here = |at: &&usize| {
            let written = &world.events[**at];
            written.order == JournalOrder::Sequenced && world.folders[written.machine] == folder
        };
        order.extend(since.iter().filter(here));
    }
    let mut attempts: Vec<(&str, String, usize)> = (since.iter())
        .filter(|at| world.events[**at].order == JournalOrder::Attempt)
        .map(|at| {
            (
                world.folders[world.events[*at].machine],
                world.id_of(*at),
                *at,
            )
        })
        .collect();
    attempts.sort();
    order.extend(attempts.into_iter().map(|(_, _, at)| at));
    records(world, &order)
}
