use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::{Group, partition};
use crate::journal::Event;
use crate::json::{Fields, Object, Value};
use crate::order::Order;
use crate::projection::Record;
use crate::projection::tests::fixture::{HERE, THERE, at, fields, id, journal};
use crate::projection::tests::{Rng, same};
use crate::replay::{Batch, replay, settle_takeovers};
use crate::state::{Knowledge, State};
use crate::testing::{creation, labels};

fn random_op(
    rng: &mut Rng,
    next_id: u128,
    target: u128,
    issues: &[u128],
    claims: &mut Vec<(u128, u128)>,
) -> (&'static str, u128, Object) {
    match rng.below(11) {
        0 => ("set", target, fields(&format!("t-{next_id}"))),
        1 => (
            "comment",
            target,
            Fields::new()
                .with("text", format!("c-{next_id}"))
                .with("author", format!("a-{}", rng.below(4)))
                .into_object(),
        ),
        2 => ("label_add", target, labels(&["x", "y"])),
        3 => ("label_remove", target, labels(&["x"])),
        4 => ("label_set", target, labels(&["z"])),
        5 => {
            let to = issues[rng.below(issues.len())];
            let kind = if rng.below(2) == 0 {
                "parent-child"
            } else {
                "related"
            };
            (
                "dep_add",
                target,
                Fields::new()
                    .with("to", id(to))
                    .with("type", kind)
                    .into_object(),
            )
        }
        6 => {
            let to = issues[rng.below(issues.len())];
            (
                "dep_remove",
                target,
                Fields::new().with("to", id(to)).into_object(),
            )
        }
        7 => {
            let mode = if rng.below(3) == 0 {
                "offline"
            } else {
                "online"
            };
            claims.push((target, next_id));
            (
                "claim",
                target,
                Fields::new().with("mode", mode).into_object(),
            )
        }
        8 if !claims.is_empty() => {
            let (claim_issue, claim_id) = claims[rng.below(claims.len())];
            (
                "release",
                claim_issue,
                Fields::new().with("claim", id(claim_id)).into_object(),
            )
        }
        9 => ("close", target, Object::new()),
        _ => (
            "reopen",
            target,
            Fields::new().with("reason", "again").into_object(),
        ),
    }
}

fn randomized_eligible_world(seed: u64) -> Vec<Record> {
    const REPLICAS: [&str; 3] = [HERE, THERE, "0000cc03"];
    let mut rng = Rng::new(seed);
    let mut records = vec![at(
        1,
        REPLICAS[0],
        &[],
        "init",
        1,
        Fields::new()
            .with("prefix", "pr")
            .with("name", "rand")
            .into_object(),
    )];
    let mut next_id = 2u128;
    let mut issues = Vec::new();
    let mut heads = [1u128; 3];
    for i in 0..16u128 {
        let m = (i as usize) % REPLICAS.len();
        let dep = if i == 0 { 1 } else { next_id - 1 };
        let key = if i > 0 && rng.below(5) == 0 {
            format!("pr-{}", rng.below(i as usize) + 1)
        } else {
            format!("pr-{}", i + 1)
        };
        records.push(at(
            next_id,
            REPLICAS[m],
            &[dep],
            "create",
            next_id,
            creation(&key),
        ));
        issues.push(next_id);
        heads = [next_id; 3];
        next_id += 1;
    }
    let mut claims = Vec::new();
    for _ in 0..120 {
        let m = rng.below(REPLICAS.len());
        let mut deps = vec![heads[m]];
        if rng.below(3) == 0 {
            let peer = rng.below(REPLICAS.len());
            if heads[peer] != heads[m] {
                deps.push(heads[peer]);
            }
        }
        let picked = issues[rng.below(issues.len())];
        let (op, target, data) = random_op(&mut rng, next_id, picked, &issues, &mut claims);
        let mut row = at(next_id, REPLICAS[m], &deps, op, target, data);
        if let Value::Object(value) = &mut row.value {
            value.insert(
                "actor".into(),
                Fields::new()
                    .with("agent", "agent")
                    .with("thread", format!("t{}", rng.below(4)))
                    .into_value(),
            );
        }
        records.push(row);
        heads[m] = next_id;
        next_id += 1;
    }
    records
}

#[test]
fn partition_matches_randomized_multi_replica_worlds() {
    static RANDOM_PREPARES: AtomicUsize = AtomicUsize::new(0);
    fn run_random_groups(groups: &[Group<'_>]) {
        RANDOM_PREPARES.fetch_add(1, Ordering::Relaxed);
        groups.iter().rev().for_each(Group::apply);
    }

    RANDOM_PREPARES.store(0, Ordering::Relaxed);
    let mut partitioned_worlds = 0usize;
    for seed in 1..=20 {
        let rows = randomized_eligible_world(seed);
        let mut j = journal(&rows);
        let expected = replay(j.clone()).unwrap();
        assert!(
            expected.integrity.is_empty(),
            "seed {seed}: {:?}",
            expected.integrity
        );
        let (order, heads) = Order::with_frontier(j.settled_view());
        let mut events = j.into_parts().events;
        let applying: Vec<_> = events
            .values_mut()
            .map(|event| Some(Event::take_rest(event)))
            .collect();
        let mut inert = HashMap::new();
        let takeovers =
            settle_takeovers(&expected.knowledge, &order.ordered, &applying, &mut inert);
        assert!(inert.is_empty(), "seed {seed}");
        for count in 2..=4 {
            let grouped = partition(
                count,
                run_random_groups,
                &expected.knowledge,
                &order.ordered,
                &applying,
                &takeovers,
            )
            .expect("eligible randomized world must take the parallel path");
            let mut initial = State::new(Knowledge::default());
            initial.placed_heads = heads.clone();
            initial.pending.clone_from(&expected.pending);
            initial.integrity.clone_from(&expected.integrity);
            let mut batch = Batch::new(initial);
            batch.install(grouped);
            let actual = batch.finish(expected.knowledge.clone());
            assert!(same(&expected, &actual), "seed {seed}, count {count}");
            partitioned_worlds += 1;
        }
    }
    assert_eq!(partitioned_worlds, 60);
    assert_eq!(RANDOM_PREPARES.load(Ordering::Relaxed), 60);
}
