use crate::json::{Object, Value};
use crate::replay::replay;
use crate::state::{Rename, asked, used};

use super::super::awaiting::{by_key, creating, fnv, on, rendered};
use super::super::batches::Schedule;
use super::super::{World, load};

const STEMS: [&str; 3] = ["pr-n", "pr-n.3", "pr-m"];

const NEAR_MOST: &str = "17014118346046923173168730371588410572";

fn numbered(world: &mut World) -> String {
    let stem = STEMS[world.rng.below(STEMS.len())];
    let n = world.rng.below(14);
    let number = match world.rng.below(25) {
        0 | 1 => format!("0{n}"),
        2 => format!("{NEAR_MOST}{}", 5 + world.rng.below(5)),
        3 => "9".repeat(40),
        _ => n.to_string(),
    };
    format!("{stem}.{number}")
}

fn imported(world: &World, m: usize, issue: &str) -> Vec<String> {
    (world.machines[m].known.iter())
        .map(|at| &world.events[*at].value)
        .filter(|value| value.get("id").and_then(Value::as_str) == Some(issue))
        .filter_map(|value| value.get("data")?.get("dangling")?.as_array())
        .flatten()
        .filter_map(|dep| Some(dep.get("depends_on_id")?.as_str()?.to_owned()))
        .collect()
}

fn act(world: &mut World, m: usize) {
    let (issues, _) = world.issues(m);
    let roll = world.rng.below(100);
    let issue = world.rng.pick(&issues).cloned();
    let Some(issue) = issue.filter(|_| roll >= 55) else {
        let made = numbered(world);
        let mut named = Vec::new();
        if world.rng.chance(40) {
            for _ in 0..1 + world.rng.below(3) {
                let kind = [Some("blocks"), Some("related"), None][world.rng.below(3)];
                named.push(on(&numbered(world), kind, &[]));
            }
        }
        world.write(m, "create", None, creating(&made, named));
        return;
    };
    let mut data = Object::new();
    let op = if roll < 85 {
        let waited = imported(world, m, &issue);
        let key = match world.rng.pick(&waited).cloned() {
            Some(key) if world.rng.chance(80) => key,
            _ => numbered(world),
        };
        data = by_key(&key, None);
        "dep_remove"
    } else {
        let mut fields = Object::new();
        fields.insert("title".into(), Value::from(format!("t{roll}")));
        data.insert("fields".into(), Value::from(fields));
        "set"
    };
    world.write(m, op, Some(issue), data);
}

#[derive(Debug, Default)]
struct Exercised {
    renames: usize,
    far: usize,
    applied: usize,
    asked: usize,
    awaited: usize,
    used: used::Used,
}

fn counted(rename: &Rename) -> Option<u64> {
    let number = |key: &str| key.rsplit_once('.')?.1.parse::<u64>().ok();
    number(&rename.to)?.checked_sub(number(&rename.from)?)
}

const BEFORE_THE_RUNS: u64 = 0xe7ed_ea64_8d13_2e1f;

#[test]
fn histories_of_numbered_keys_agree_every_way_and_with_replay_before_the_runs() {
    let mut digest = 0xcbf2_9ce4_8422_2325;
    let mut exercised = Exercised::default();
    used::taken();
    for seed in 0..20 {
        let checked = Schedule::NUMBERED.project_batches(20_261_026 + seed, 40, act, |_, _| {});
        exercised.applied += checked.applied;
        let world = checked.world;
        asked::taken();
        let everything: Vec<usize> = (0..world.events.len()).collect();
        let state = replay(load(&world, &everything)).unwrap();
        for ask in asked::taken() {
            exercised.asked += 1;
            exercised.awaited += usize::from(ask.awaited);
        }
        digest = fnv(digest, rendered(&state).as_bytes());
        exercised.renames += state.renames().len();
        exercised.far += (state.renames().iter())
            .filter(|rename| counted(rename).is_some_and(|n| n >= 3))
            .count();
    }
    exercised.used = used::taken();
    let seen = &exercised;
    assert!(
        seen.renames > 300 && seen.far > 50 && seen.applied > 300 && seen.awaited > 50,
        "{exercised:?}"
    );
    let used = seen.used;
    assert!(
        used.skipped > 1_000 && used.split > 50 && used.compared > 3 * seen.renames,
        "{exercised:?}"
    );
    assert_eq!(digest, BEFORE_THE_RUNS, "{digest:#x}, {exercised:?}");
}
