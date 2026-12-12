use super::super::batches::Schedule;
use super::super::{World, load};
use super::{by_key, creating, edges, fnv, on, rendered};

use crate::id::EventId;
use crate::json::{Object, Value};
use crate::projection::tests::edges::AnswerCoverage;
use crate::replay::replay;
use crate::state::{State, asked};
use crate::time::event_time;

const MADE: usize = 25;
const NAMED: usize = 30;

fn key(n: usize) -> String {
    format!("pr-k{n}")
}

const KINDS: [Option<&str>; 5] = [
    Some("blocks"),
    Some("related"),
    Some("parent-child"),
    None,
    Some(""),
];

fn act(world: &mut World, m: usize) {
    let (issues, _) = world.issues(m);
    let roll = world.rng.below(100);
    let issue = world.rng.pick(&issues).cloned();
    let mut data = Object::new();
    let Some(issue) = issue.filter(|_| roll >= 35) else {
        let made = key(world.rng.below(MADE));
        let mut named = Vec::new();
        if world.rng.chance(70) {
            for n in 0..1 + world.rng.below(4) {
                let target = if world.rng.chance(10) {
                    made.clone()
                } else {
                    key(world.rng.below(NAMED))
                };
                let kind = KINDS[world.rng.below(KINDS.len())];
                let mut extra = Vec::new();
                let tag = format!("m{roll}.{n}");
                if world.rng.chance(30) {
                    extra.push(("metadata", tag.as_str()));
                }
                if world.rng.chance(20) {
                    extra.push(("created_by", "importer"));
                }
                if world.rng.chance(10) {
                    extra.push(("thread_id", "t9"));
                }
                named.push(on(&target, kind, &extra));
            }
        }
        world.write(m, "create", None, creating(&made, named));
        return;
    };
    let kind = |world: &mut World| ["blocks", "related", "parent-child"].get(world.rng.below(4));
    let op = match roll {
        35..=59 => {
            data = by_key(&key(world.rng.below(NAMED)), kind(world).copied());
            "dep_remove"
        }
        60..=74 => {
            let to = world.rng.pick(&issues).cloned().unwrap_or_default();
            data.insert("to".into(), Value::from(to));
            data.insert(
                "type".into(),
                kind(world).map_or(Value::Null, |k| Value::from(*k)),
            );
            "dep_remove"
        }
        75..=84 => {
            let to = world.rng.pick(&issues).cloned().unwrap_or_default();
            data.insert("to".into(), Value::from(to));
            data.insert("type".into(), Value::from("blocks"));
            data.insert("meta".into(), Value::from(Object::new()));
            "dep_add"
        }
        _ => {
            let mut fields = Object::new();
            fields.insert("title".into(), Value::from(format!("t{roll}")));
            data.insert("fields".into(), Value::from(fields));
            "set"
        }
    };
    world.write(m, op, Some(issue), data);
}

#[derive(Debug, Default)]
struct Exercised {
    waited: usize,
    waiting: usize,
    own: usize,
    renames: usize,
    applied: usize,
    asked: usize,
    awaited: usize,
    mid_batch: usize,
}

impl Exercised {
    fn count(&mut self, state: &State) {
        let places: std::collections::HashMap<EventId, usize> = (state.issues().enumerate())
            .map(|(at, issue)| (issue.uid(), at))
            .collect();
        for issue in state.issues() {
            let created = event_time(issue.uid().millis());
            for (edge, meta) in issue.hydrated().unwrap().dep_tags().active() {
                let meta = edges::shown(meta);
                let imported = meta.get("created_at").and_then(Value::as_str) == Some(&*created)
                    || meta.get("created_by").and_then(Value::as_str) == Some("importer");
                let later = (edge.to().id().and_then(|to| places.get(&to)))
                    .is_some_and(|to| *to > places[&issue.uid()]);
                self.waited += usize::from(imported && later);
            }
            self.waiting += issue.dangling().len();
            self.own += (issue.dangling().iter())
                .filter(|dep| dep.depends_on_id() == issue.key())
                .count();
        }
        self.renames += state.renames().len();
    }

    fn asks(&mut self) {
        for ask in asked::taken() {
            self.asked += 1;
            self.awaited += usize::from(ask.awaited);
            self.mid_batch += usize::from(ask.mid_batch);
        }
    }
}

fn claims_as_collected(state: &State) {
    let collected = state.claimed_keys();
    let mut keys: Vec<String> = collected.iter().map(|key| (*key).to_owned()).collect();
    keys.extend((0..NAMED + 5).map(key));
    for rename in state.renames() {
        keys.extend([rename.from.clone(), format!("{}0", rename.from)]);
    }
    for key in &keys {
        let claimed = state.claims_key(key);
        assert_eq!(claimed, collected.contains(key.as_str()), "{key}");
    }
}

const BEFORE_THE_INDEX: u64 = 0xbffd_7bce_ab55_9b7c;

#[test]
fn histories_heavy_in_imports_that_wait_agree_every_way_and_with_replay_before_the_index() {
    let mut digest = 0xcbf2_9ce4_8422_2325;
    let mut exercised = Exercised::default();
    let mut answers = Vec::new();
    for seed in 0..30 {
        let mut answered = edges::START;
        const BATCHES: usize = 50;
        let checked =
            Schedule::AWAITING.project_batches(20_261_015 + seed, BATCHES, act, |n, state| {
                let coverage = if n + 1 == BATCHES {
                    AnswerCoverage::EveryWay
                } else {
                    AnswerCoverage::Direct
                };
                answered = edges::fold(answered, state, coverage);
            });
        exercised.applied += checked.applied;
        let world = checked.world;
        let everything: Vec<usize> = (0..world.events.len()).collect();
        let state = replay(load(&world, &everything)).unwrap();
        exercised.asks();
        claims_as_collected(&state);
        asked::taken();
        digest = fnv(digest, rendered(&state).as_bytes());
        exercised.count(&state);
        answers.push((seed, answered));
    }
    let seen = &exercised;
    assert!(
        seen.waited > 500
            && seen.waiting > 500
            && seen.own > 50
            && seen.renames > 500
            && seen.applied > 500,
        "{exercised:?}"
    );
    assert!(
        seen.asked > seen.renames && seen.awaited > 100 && seen.mid_batch > 500,
        "{exercised:?}"
    );
    assert_eq!(digest, BEFORE_THE_INDEX, "{digest:#x}");
    edges::pinned("awaiting", &answers);
}
