use std::collections::BTreeSet;

use super::{Window, joined, unseen};
use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::Value;
use crate::order::causal_order;
use crate::projection::Record;
use crate::projection::tests::{HistoryKind, Rng, history};
use crate::replay::tests::interleaved;

const SEEDS: u64 = 8;
const BATCHES: usize = 30;
const STEPS: usize = 10;

const T: u64 = 1_792_000_000_000;

fn taken_in(records: &[Record], order: &[usize]) -> Journal {
    let mut journal =
        crate::projection::journal_of(order.iter().filter_map(|at| records.get(*at)).cloned());
    journal.settle();
    journal
}

#[track_caller]
fn check_frontiers(journal: &Journal, placed: &BTreeSet<EventId>, frontier: &[EventId]) {
    let settled = journal.settled().unwrap();
    let mut all: BTreeSet<_> = settled.events().keys().copied().collect();
    let mut visible = placed.clone();
    for (id, event) in settled.events() {
        let trusted = placed.contains(id) && !settled.quarantined().contains_key(id);
        for dep in event.deps() {
            all.remove(dep);
            if trusted {
                visible.remove(dep);
            }
        }
    }
    assert_eq!(settled.frontier(), all.into_iter().collect::<Vec<_>>());
    assert_eq!(frontier, visible.into_iter().collect::<Vec<_>>());
    assert_eq!(super::placed_frontier(settled), frontier);
}

#[test]
fn a_growing_store_shows_every_event_once_and_in_causal_order() {
    let mut quarantined = 0;
    for seed in 0..SEEDS {
        for flawed in [false, true] {
            let records = history(
                20_261_017 + seed,
                BATCHES,
                if flawed {
                    HistoryKind::Flawed
                } else {
                    HistoryKind::Valid
                },
            );
            let mut rng = Rng::new(seed);
            let order = interleaved(&records, &mut rng);
            let mut cuts: Vec<usize> = (0..STEPS).map(|_| rng.below(order.len() + 1)).collect();
            cuts.push(order.len());
            cuts.sort_unstable();
            let (mut frontier, mut before) = (Vec::new(), BTreeSet::new());
            let mut quarantined_before = BTreeSet::new();
            for (step, cut) in cuts.into_iter().enumerate() {
                let at = format!("seed {seed}, flawed {flawed}, step {step}");
                let journal = taken_in(&records, &order[..cut]);
                let (ordered, _) = causal_order(journal.settled().unwrap());
                let now: BTreeSet<EventId> = (ordered.iter().copied())
                    .filter(|id| journal.event(*id).is_some_and(|e| e.op_name() != "init"))
                    .collect();
                assert!(before.is_subset(&now), "{at}: an event shown went missing");
                let window = match step {
                    0 => Window::All,
                    _ => Window::After(&frontier),
                };
                let got = unseen(journal.settled().unwrap(), window);
                assert!(got.placed.is_sorted(), "{at}");
                let placed: BTreeSet<EventId> = ordered.iter().copied().collect();
                assert_eq!(got.placed.iter().copied().collect::<BTreeSet<_>>(), placed);
                let kept = joined(&got.frontier, &got.placed, &frontier);
                assert_eq!(kept, got.frontier, "{at}");
                let positions: Vec<usize> = (got.events.iter())
                    .map(|id| ordered.iter().position(|o| o == id).unwrap())
                    .collect();
                assert!(positions.is_sorted(), "{at}: not in causal order");
                let shown: BTreeSet<EventId> = got.events.iter().copied().collect();
                assert_eq!(shown.len(), got.events.len(), "{at}: an event shown twice");
                let new: BTreeSet<EventId> = now.difference(&before).copied().collect();
                let hidden: Vec<_> = new.difference(&shown).collect();
                assert!(
                    hidden.is_empty(),
                    "{at}: taken for seen unshown: {hidden:?}"
                );
                let quarantined_now: BTreeSet<EventId> =
                    journal.quarantined().keys().copied().collect();
                let turned = (before.iter())
                    .any(|id| quarantined_now.contains(id) && !quarantined_before.contains(id));
                if !turned {
                    assert_eq!(shown, new, "{at}: shown again");
                }
                check_frontiers(&journal, &placed, &got.frontier);
                quarantined += quarantined_now.len();
                (frontier, before, quarantined_before) = (got.frontier, now, quarantined_now);
            }
        }
    }
    assert!(quarantined > 0, "no store held a quarantined id");
}

#[test]
fn two_reads_that_saw_different_events_mark_what_both_placed_once_joined() {
    let (mut exact, mut turned) = (0, 0);
    for seed in 0..SEEDS {
        for flawed in [false, true] {
            let at = format!("seed {seed}, flawed {flawed}");
            let records = history(
                20_261_018 + seed,
                BATCHES,
                if flawed {
                    HistoryKind::Flawed
                } else {
                    HistoryKind::Valid
                },
            );
            let mut rng = Rng::new(seed);
            let (one, two) = (
                interleaved(&records, &mut rng),
                interleaved(&records, &mut rng),
            );
            let first = taken_in(&records, &one[..rng.below(one.len() + 1)]);
            let second = taken_in(&records, &two[..rng.below(two.len() + 1)]);
            let all = taken_in(&records, &one);
            let (a, b) = (
                unseen(first.settled().unwrap(), Window::All),
                unseen(second.settled().unwrap(), Window::All),
            );
            let kept = joined(&b.frontier, &b.placed, &a.frontier);
            let later = unseen(all.settled().unwrap(), Window::After(&kept));
            let both: BTreeSet<EventId> = a.placed.iter().chain(&b.placed).copied().collect();
            let (ordered, _) = causal_order(all.settled().unwrap());
            let unread: BTreeSet<EventId> = (ordered.iter().copied())
                .filter(|id| !both.contains(id))
                .filter(|id| all.event(*id).is_some_and(|e| e.op_name() != "init"))
                .collect();
            let shown: BTreeSet<EventId> = later.events.iter().copied().collect();
            let hidden: Vec<_> = unread.difference(&shown).collect();
            assert!(
                hidden.is_empty(),
                "{at}: taken for seen unshown: {hidden:?}"
            );
            let quarantined_since = |read: &Journal, placed: &[EventId]| {
                (placed.iter()).any(|id| {
                    all.quarantined().contains_key(id) && !read.quarantined().contains_key(id)
                })
            };
            if quarantined_since(&first, &a.placed) || quarantined_since(&second, &b.placed) {
                turned += 1;
            } else {
                assert_eq!(shown, unread, "{at}: shown again");
                exact += 1;
            }
        }
    }
    assert!(
        exact > 0 && turned < exact,
        "{exact} exact, {turned} turned"
    );
}

fn event(n: u64, millis: u64, replica: &str, deps: &[EventId], text: &str) -> (EventId, Value) {
    let id = beadroll_test_support::events::id_at(millis, n);
    (
        EventId::parse(&id).unwrap(),
        crate::testing::comment(&id, replica, deps, text),
    )
}

fn journal(records: &[(&Value, bool)]) -> Journal {
    let mut journal = Journal::new();
    for (value, attempt) in records {
        let replica = value.get("replica").and_then(Value::as_str).unwrap();
        let origin = if *attempt { "claims" } else { "000001.jsonl" };
        journal.add(
            (*value).clone(),
            replica,
            origin,
            if !attempt {
                JournalOrder::Sequenced
            } else {
                JournalOrder::Attempt
            },
        );
    }
    journal.settle();
    journal
}

#[test]
fn a_linear_history_keeps_its_last_event_and_shows_what_comes_after() {
    let (a, ea) = event(1, T, "0000aa", &[], "a");
    let (b, eb) = event(2, T + 1, "0000aa", &[a], "b");
    let first = unseen(
        journal(&[(&ea, false), (&eb, false)]).settled().unwrap(),
        Window::All,
    );
    assert_eq!((first.events, &first.frontier), (vec![a, b], &vec![b]));
    let (c, ec) = event(3, T + 2, "0000aa", &[b], "c");
    let three = journal(&[(&ea, false), (&eb, false), (&ec, false)]);
    let later = unseen(three.settled().unwrap(), Window::After(&first.frontier));
    assert_eq!((later.events, later.frontier), (vec![c], vec![c]));
    assert!(
        unseen(three.settled().unwrap(), Window::After(&[c]))
            .events
            .is_empty()
    );
}

#[test]
fn a_frontier_keeps_what_another_read_saw_and_this_one_did_not() {
    let (a, ea) = event(1, T, "0000aa", &[], "a");
    let (b, eb) = event(2, T + 1, "0000aa", &[a], "b");
    let (x, ex) = event(3, T + 2, "0000bb", &[a], "on another machine");
    let one = unseen(
        journal(&[(&ea, false), (&eb, false)]).settled().unwrap(),
        Window::All,
    );
    let other = unseen(
        journal(&[(&ea, false), (&ex, false)]).settled().unwrap(),
        Window::All,
    );
    assert_eq!(one.placed, [a, b]);
    let kept = joined(&one.frontier, &one.placed, &other.frontier);
    assert_eq!(kept, [b, x]);
    let (c, ec) = event(4, T + 3, "0000aa", &[b, x], "c");
    let all = journal(&[(&ea, false), (&eb, false), (&ex, false), (&ec, false)]);
    let later = unseen(all.settled().unwrap(), Window::After(&kept));
    assert_eq!(later.events, [c]);
    assert_eq!(joined(&later.frontier, &later.placed, &kept), [c]);
}

#[test]
fn an_event_that_arrives_late_shows_whatever_its_clock_said() {
    let (a, ea) = event(1, T, "0000aa", &[], "a");
    let (b, eb) = event(2, T + 10, "0000aa", &[a], "b");
    let first = unseen(
        journal(&[(&ea, false), (&eb, false)]).settled().unwrap(),
        Window::All,
    );
    let (x, ex) = event(3, T - 604_800_000, "0000bb", &[a], "late");
    let all = journal(&[(&ea, false), (&eb, false), (&ex, false)]);
    let later = unseen(all.settled().unwrap(), Window::After(&first.frontier));
    assert_eq!((later.events, later.frontier), (vec![x], vec![x, b]));
}

fn missing_cause() -> ([EventId; 3], Journal, Journal) {
    let (a, ea) = event(1, T, "0000aa", &[], "a");
    let (b, eb) = event(2, T + 1, "0000bb", &[a], "cause");
    let (c, ec) = event(3, T + 2, "0000bb", &[a, b], "effect");
    let partial = journal(&[(&ea, false), (&ec, false)]);
    let complete = journal(&[(&ea, false), (&eb, false), (&ec, false)]);
    ([a, b, c], partial, complete)
}

#[test]
fn an_event_waiting_for_a_cause_shows_once_the_cause_arrives() {
    let ([a, b, c], partial, complete) = missing_cause();
    let first = unseen(partial.settled().unwrap(), Window::All);
    assert_eq!((first.events, &first.frontier), (vec![a], &vec![a]));
    let later = unseen(complete.settled().unwrap(), Window::After(&first.frontier));
    assert_eq!((later.events, later.frontier), (vec![b, c], vec![c]));
}

#[test]
fn a_cause_a_quarantined_id_names_is_shown_when_it_arrives_late() {
    let (a, ea) = event(1, T, "0000aa", &[], "a");
    let (x, ex) = event(2, T + 1, "0000bb", &[a], "the late cause");
    let (q, eq) = event(3, T + 2, "0000aa", &[a, x], "one content");
    let (_, other) = event(3, T + 2, "0000aa", &[a, x], "another");
    let first = journal(&[(&ea, false), (&eq, false), (&other, true)]);
    assert!(first.quarantined().contains_key(&q));
    let shown = unseen(first.settled().unwrap(), Window::All);
    assert_eq!((shown.events, &shown.frontier), (vec![a, q], &vec![a, q]));
    let all = journal(&[(&ea, false), (&ex, false), (&eq, false), (&other, true)]);
    let later = unseen(all.settled().unwrap(), Window::After(&shown.frontier));
    assert_eq!(later.events, [x], "x was never shown");
}

#[test]
fn a_first_window_shows_what_is_recent_and_counts_the_rest() {
    let (init, mut ei) = event(1, T - 3_000_000, "0000aa", &[], "");
    if let Value::Object(object) = &mut ei {
        object.insert("op".into(), Value::from("init"));
    }
    let (a, ea) = event(2, T - 2_000_000, "0000aa", &[init], "old");
    let (b, eb) = event(3, T, "0000aa", &[a], "recent");
    let all = journal(&[(&ei, false), (&ea, false), (&eb, false)]);
    let window = unseen(all.settled().unwrap(), Window::Since(T - 1_000_000));
    assert_eq!((window.events, window.earlier), (vec![b], 1));
    assert_eq!(window.frontier, [b]);
    assert_eq!(
        unseen(all.settled().unwrap(), Window::All).events,
        [a, b],
        "init is never shown"
    );
}

#[test]
fn placed_frontier_omits_events_waiting_for_a_missing_cause() {
    let ([a, b, c], partial, complete) = missing_cause();
    let settled = partial.settled().unwrap();
    assert_eq!(settled.frontier(), vec![c]);
    let placed = super::placed_frontier(settled);
    assert_eq!(placed, vec![a]);
    let after = unseen(complete.settled().unwrap(), Window::After(&placed));
    assert_eq!((after.events, after.frontier), (vec![b, c], vec![c]));
}
