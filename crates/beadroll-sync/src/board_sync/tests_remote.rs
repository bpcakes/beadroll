//! The same steps over git and over a server, which must leave the same boards behind.

mod board;
mod server;
mod steps;
mod storage;

use board::STORES;
use steps::Step::{
    self, AnswerLost, Append, CutOff, Delete, Exchange, LostOnTheWay, Overtaken, Pull,
    PullAndExchange, Refused, Restore, RollBack, Unreachable,
};
use steps::agree_on;

#[test]
fn stores_exchange_what_they_append() {
    let steps = [Append(0), Exchange(0), Append(1), Exchange(1), Pull(2)];
    let left = agree_on(&steps);
    assert_eq!(left.stores[1].journals, left.stores[2].journals);
    assert_eq!(left.published.unwrap().len(), 2);
}

#[test]
fn a_store_that_is_overtaken_publishes_on_top() {
    let left = agree_on(&[Overtaken(0, 1), Overtaken(1, 0), Exchange(2)]);
    assert_eq!(left.stores[1].journals, left.stores[2].journals);
}

#[test]
fn an_answer_that_is_lost_is_settled_by_the_next_exchange() {
    agree_on(&[Append(0), AnswerLost(0), Append(0), Exchange(0)]);
    agree_on(&[Append(0), AnswerLost(0), Append(1), Exchange(1), Pull(0)]);
    let left = agree_on(&[
        Append(0),
        LostOnTheWay(0),
        Append(1),
        Exchange(1),
        Exchange(0),
    ]);
    assert!(left.stores[0].marker.is_none());
    // It may still land, so only the exchange that publishes again can settle it.
    let left = agree_on(&[Append(0), LostOnTheWay(0), Pull(0)]);
    assert!(left.stores[0].marker.is_some());
}

#[test]
fn a_refused_or_unreachable_store_keeps_what_it_has() {
    agree_on(&[
        Append(0),
        Refused(0),
        Unreachable(0),
        Exchange(0),
        Refused(0),
    ]);
}

#[test]
fn a_board_that_is_gone_or_rolled_back_takes_no_record_with_it() {
    agree_on(&[
        Append(0),
        Exchange(0),
        Delete,
        Exchange(0),
        Pull(1),
        Restore,
        Exchange(1),
    ]);
    let left = agree_on(&[
        Append(0),
        Exchange(0),
        Append(1),
        Exchange(1),
        RollBack,
        Exchange(1),
    ]);
    assert_eq!(left.published.unwrap().len(), 2);
}

#[test]
fn versions_lost_with_a_restored_backup_are_not_taken_for_those_that_replace_them() {
    let left = agree_on(&[
        Append(0),
        Exchange(0),
        Append(1),
        Exchange(1),
        Append(0),
        Exchange(0),
        RollBack,
        RollBack,
        Append(2),
        Exchange(2),
        Append(2),
        Exchange(2),
        Exchange(0),
        Exchange(1),
        Exchange(2),
    ]);
    assert_eq!(left.published.unwrap().len(), 3);
    for store in &left.stores {
        assert_eq!(store.journals, left.stores[0].journals);
    }
}

#[test]
fn a_lost_push_is_not_settled_by_another_of_the_same_content() {
    let lost = [
        Append(0),
        Exchange(0),
        Pull(1),
        RollBack,
        LostOnTheWay(0),
        Exchange(1),
    ];
    agree_on(&[&lost[..], &[Pull(0)]].concat());
    agree_on(&[&lost[..], &[PullAndExchange(0)]].concat());
}

#[test]
fn a_connection_may_be_lost_before_publishing() {
    let publishing = [Append(0), CutOff(0), Pull(0), Append(1), Exchange(1)];
    // Whoever has nothing to publish does not notice.
    let not_publishing = [Exchange(0), CutOff(0), Append(0), Exchange(0)];
    agree_on(&[&publishing[..], &not_publishing].concat());
}

#[test]
fn an_exchange_may_start_from_what_a_pull_has_seen() {
    agree_on(&[
        Append(0),
        PullAndExchange(0),
        PullAndExchange(1),
        Exchange(0),
    ]);
}

#[test]
fn generated_steps_leave_the_same_boards_over_git_and_over_a_server() {
    for seed in 1..=3 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut steps: Vec<Step> = Vec::new();
        for _ in 0..12 {
            let store = rng.usize(..STORES);
            let other = (store + rng.usize(1..STORES)) % STORES;
            steps.push(match rng.u8(..16) {
                0..=3 => Append(store),
                4..=6 => Exchange(store),
                7 => Pull(store),
                8 => PullAndExchange(store),
                9 | 10 => Overtaken(store, other),
                11 => AnswerLost(store),
                12 => LostOnTheWay(store),
                13 => [Refused(store), CutOff(store)][rng.usize(..2)],
                14 => RollBack,
                _ => [Delete, Restore][rng.usize(..2)],
            });
        }
        // Whatever happened, the stores can still agree.
        steps.extend([
            Restore,
            Exchange(0),
            Exchange(1),
            Exchange(2),
            Exchange(0),
            Exchange(1),
        ]);
        let left = agree_on(&steps);
        for store in &left.stores {
            assert_eq!(store.journals, left.stores[0].journals, "{steps:?}");
        }
    }
}
