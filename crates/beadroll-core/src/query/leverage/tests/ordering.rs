use std::cmp::Ordering;
use std::collections::HashMap;

use super::{Builder, EventId, IssueLeverage, SortOrder};
use crate::event::Field;
use crate::json::Value;
use crate::state::Issue;

fn reference(
    a: &Issue,
    b: &Issue,
    order: SortOrder,
    metrics: &HashMap<EventId, IssueLeverage>,
) -> Ordering {
    let x = &metrics[&a.uid()];
    let y = &metrics[&b.uid()];
    fn created(issue: &Issue) -> &str {
        issue
            .get(Field::CreatedAt)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
    let epic = |info: &IssueLeverage| match order {
        SortOrder::EpicFinish => info.epic_remaining.unwrap_or(usize::MAX),
        _ => 0,
    };
    epic(x)
        .cmp(&epic(y))
        .then_with(|| x.effective_priority.cmp(&y.effective_priority))
        .then_with(|| y.unblocks_now.cmp(&x.unblocks_now))
        .then_with(|| y.unblocks_transitive.cmp(&x.unblocks_transitive))
        .then_with(|| y.downstream_depth.cmp(&x.downstream_depth))
        .then_with(|| a.priority().cmp(&b.priority()))
        .then_with(|| created(a).cmp(created(b)))
        .then_with(|| a.key().cmp(b.key()))
}

#[test]
fn sorting_with_and_without_returned_metrics_preserves_the_entire_ranking() {
    let mut b = Builder::new("ex");
    let [a, other] = b.epics(["ex-a", "ex-b"], 2);
    let [root, left, right, leaf, extra, done] =
        b.tasks(["ex-r", "ex-l", "ex-q", "ex-f", "ex-x", "ex-d"], 2);
    b.blocks(&left, &root);
    b.blocks(&right, &root);
    b.blocks(&leaf, &left);
    b.blocks(&leaf, &right);
    let urgent = b.create("ex-u", "task", 0);
    b.blocks(&urgent, &leaf);
    b.parent(&root, &a);
    b.parent(&left, &a);
    b.parent(&extra, &other);
    b.parent(&done, &other);
    b.close(&done);
    let state = b.build();
    let readiness = state.readiness();
    let leverage = state.leverage_with(&readiness);
    let mut issues: Vec<_> = state.issues().collect();
    issues.push(state.resolve("ex-r").unwrap());
    let expected: HashMap<_, _> = issues
        .iter()
        .map(|issue| (issue.uid(), leverage.of(issue)))
        .collect();
    let keys = |items: &[&Issue]| items.iter().map(|issue| issue.uid()).collect::<Vec<_>>();
    for order in [SortOrder::Leverage, SortOrder::EpicFinish] {
        for _ in 0..issues.len() {
            issues.rotate_left(1);
            let mut reference_order = issues.clone();
            reference_order.sort_by(|a, b| reference(a, b, order, &expected));
            let mut ranked = issues.clone();
            leverage.sort(&mut ranked, order);
            assert_eq!(keys(&ranked), keys(&reference_order));
            let mut annotated = issues.clone();
            let metrics = leverage.sort_with_metrics(&mut annotated, order);
            assert_eq!(metrics, expected);
            assert_eq!(keys(&annotated), keys(&reference_order));
        }
    }
}
