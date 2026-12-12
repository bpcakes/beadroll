use super::super::{Appended, Extended, Projection, project};
use super::{
    TextFile, World, WriteBack, answers_alike, equal, load, owned, read_back, read_in, records,
    same, whole,
};
use crate::replay::replay;
use crate::state::State;

pub(super) struct Checked {
    pub(super) world: World,
    pub(super) applied: usize,
    pub(super) appended: usize,
    pub(super) held: Vec<usize>,
    tracks: [(Projection, TextFile, WriteBack, bool); WriteBack::EVERY.len()],
}

impl Checked {
    pub(super) fn check_reads(&mut self, mut check: impl FnMut(WriteBack, &State)) {
        for (projection, file, back, _) in &mut self.tracks {
            let read = whole(&read_back(projection, file, *back), file);
            check(*back, read.state());
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Schedule {
    local_write: u64,
    remote_sync: u64,
    remote_actions: usize,
    race: Option<u64>,
}

impl Schedule {
    pub(super) const AWAITING: Self = Self {
        local_write: 60,
        remote_sync: 70,
        remote_actions: 3,
        race: None,
    };
    pub(super) const NUMBERED: Self = Self {
        local_write: 50,
        remote_sync: 40,
        remote_actions: 4,
        race: None,
    };
    pub(super) const OWNED: Self = Self {
        race: Some(15),
        ..Self::AWAITING
    };
    const MIXED: Self = Self {
        race: Some(10),
        ..Self::AWAITING
    };

    pub(super) fn next(self, world: &mut World, act: fn(&mut World, usize)) -> Vec<usize> {
        loop {
            let m = world.rng.below(world.machines.len());
            if m == 0 {
                if !world.rng.chance(self.local_write) {
                    return world.sync(0);
                }
                let before = world.events.len();
                for _ in 0..1 + world.rng.below(3) {
                    if world.chained && world.rng.chance(10) {
                        world.chain_flaw(0);
                    } else {
                        act(world, 0);
                    }
                }
                return (before..world.events.len()).collect();
            }
            if world.flawed && m == 3 && !world.rng.chance(20) {
                continue;
            }
            if m == 4 && !world.rng.chance(5) {
                continue;
            }
            if self.race.is_some_and(|chance| world.rng.chance(chance)) {
                world.race();
                continue;
            }
            world.pays(m);
            if world.rng.chance(self.remote_sync) {
                world.sync(m);
            }
            for _ in 0..1 + world.rng.below(self.remote_actions) {
                if world.chained && world.rng.chance(6) {
                    world.chain_flaw(m);
                } else if world.flawed && world.rng.chance(15) {
                    world.flaw(m);
                } else {
                    act(world, m);
                }
            }
            world.sync(m);
        }
    }

    pub(super) fn project_batches(
        self,
        seed: u64,
        batches: usize,
        act: fn(&mut World, usize),
        mut observe: impl FnMut(usize, &State),
    ) -> Checked {
        let mut world = World::new(seed);
        let (mut held, first) = world.start_projection();
        let mut tracks = WriteBack::EVERY.map(|back| (first.clone(), TextFile::new(), back, false));
        let (mut applied, mut appended) = (0, 0);
        for n in 0..batches {
            let batch = self.next(&mut world, act);
            let reading_back = world.rng.chance(50);
            held.extend(&batch);
            let full = world.checked_projection(&held, seed);
            observe(n, full.state());
            let records = Appended::from(records(&world, &batch));
            tracks = tracks.map(|(mut projection, mut file, back, mut read)| {
                if reading_back {
                    projection = read_back(&projection, &mut file, back);
                    read = true;
                }
                let about = projection.about(&records);
                read_in(projection.state_mut(), &file, Some(about.clone()));
                let before = owned::histories(projection.state(), &about);
                let projection = match projection.extend(records.clone()).unwrap() {
                    Extended::Applied(extended) => {
                        assert!(
                            equal(&whole(&extended, &file), &full),
                            "seed {seed}, {back:?}"
                        );
                        if back == WriteBack::Encoded {
                            applied += 1;
                            appended +=
                                usize::from(read && owned::added(&before, extended.state()));
                        }
                        *extended
                    }
                    Extended::Replay => {
                        read = false;
                        full.clone()
                    }
                };
                (projection, file, back, read)
            });
        }
        Checked {
            world,
            applied,
            appended,
            held,
            tracks,
        }
    }
}

impl World {
    pub(super) fn start_projection(&mut self) -> (Vec<usize>, Projection) {
        self.init();
        let held = vec![0];
        let first = project(load(self, &held)).unwrap();
        (held, first)
    }

    pub(super) fn checked_projection(&self, held: &[usize], seed: u64) -> Projection {
        let full = project(load(self, held)).unwrap();
        let replayed = replay(load(self, held)).unwrap();
        assert!(same(full.state(), &replayed), "seed {seed}");
        assert!(answers_alike(&full, &replayed), "seed {seed}");
        full
    }

    pub(super) fn next_batch(&mut self) -> Vec<usize> {
        Schedule::MIXED.next(self, Self::act)
    }
}
