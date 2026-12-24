//! The same steps over git and over a server, which must leave the same boards behind.

mod board;
mod client;
mod left;
mod server;
mod steps;
mod storage;

use beadroll_core::code::Code;
use beadroll_git::ObjectFormat;

use board::{
    Answered, Published, STORES, nowhere_on_a_server, nowhere_on_git, over_a_server, over_git,
};
use steps::Step::{
    self, AnswerLost, Append, CutOff, Delete, Exchange, LostOnTheWay, Overtaken, Pull,
    PullAndExchange, Rebind, Refused, Rejoin, ReplacedByAnother, ReplacedMeanwhile, Restore,
    RollBack, Unreachable,
};
use steps::{agree_on, agreed};

use super::BoardPublication::{Unconfirmed, Unknown};
use crate::board_tx::BoardRekeyCompletion;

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
fn another_board_at_the_same_address_is_not_taken_for_this_one() {
    let known = [Append(1), Exchange(1), Append(0), Exchange(0)];
    let restored = [
        Pull(2),
        Rebind(0),
        Restore,
        Exchange(1),
        Exchange(0),
        Exchange(2),
    ];
    let before = [ReplacedByAnother, Append(1), Exchange(1)];
    for replaced in [&before[..], &[ReplacedMeanwhile(1)]] {
        let mut taken = agreed(&[&known[..], replaced, &restored].concat());
        taken.pop().unwrap().1.assert_settled();
        let (_, known) = &taken[known.len() - 1];
        assert!(!known.stores[1].recorded.as_ref().unwrap().is_empty());

        let (answers, left) = &taken[taken.len() - restored.len()];
        let refused = matches!(
            answers[..],
            [Answered::Failed {
                code: Code::WorkspaceMismatch,
                publication: Some(Unconfirmed),
                ..
            }]
        );
        assert!(refused, "{answers:?}");
        assert!(left.published.as_ref().unwrap().is_empty());
        // So that the store may not be forgotten.
        assert!(left.stores[1].recorded.as_ref().unwrap().is_empty());
    }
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
    left.assert_settled();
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
fn a_board_is_made_once_and_joined_only_once_it_is_there() {
    let answers = |mut board: Published| -> Vec<Answered> {
        vec![board.join(0), board.make(0), board.make(1), board.join(1)]
    };
    let over_git = answers(nowhere_on_git());
    assert_eq!(answers(nowhere_on_a_server()), over_git);
    assert!(matches!(over_git[2], Answered::Failed { .. }));
    assert!(matches!(over_git[3], Answered::Joined { .. }));
}

#[test]
fn a_board_is_not_made_with_ids_of_another_format() {
    let refused = |code| Answered::Failed {
        code,
        publication: None,
        told: None,
    };
    for mut board in [nowhere_on_git(), nowhere_on_a_server()] {
        let other = board.make_in(0, ObjectFormat::Sha256);
        assert_eq!(other, refused(Code::Config));
        assert_eq!(board.join(0), refused(Code::ManifestMissing));
        assert_eq!(board.make_in(0, ObjectFormat::Sha1), Answered::Made);
        let taken = board.make_in(1, ObjectFormat::Sha256);
        assert_eq!(taken, refused(Code::Validation));
    }
}

#[test]
fn a_board_that_starts_over_with_other_ids_is_not_taken_for_this_one() {
    let answers = |mut board: Published| {
        for store in [0, 1, 2, 0, 1] {
            board.append(store);
            board.exchange_once(store);
        }
        board.append(1);
        board.start_over_in(ObjectFormat::Sha256);
        let rekeyed = Answered::refused(&board.rekey(2).unwrap_err());
        let mut answers = vec![rekeyed, board.exchange_once(1), board.pulled(0).0];
        answers.push(board.rebind(0));
        (answers, board.left())
    };
    let over_git = answers(over_git());
    assert_eq!(answers(over_a_server()), over_git);
    let (told, left) = over_git;
    for answered in &told {
        assert!(
            matches!(
                answered,
                Answered::Failed {
                    code: Code::Config,
                    ..
                }
            ),
            "{told:?}"
        );
    }
    // So that no store may be forgotten.
    for store in &left.stores {
        assert!(store.recorded.as_ref().unwrap().is_empty());
    }
}

#[test]
fn a_push_to_a_board_that_started_over_with_other_ids_stays_on_record() {
    let answers = |mut board: Published| {
        board.append(0);
        board.exchange_once(0);
        board.append(0);
        let mut started_over = false;
        let pushed = board.exchange(&board.stores[0], None, || {
            if !std::mem::replace(&mut started_over, true) {
                board.start_over_in(ObjectFormat::Sha256);
            }
        });
        let left = board.left();
        (pushed, left, board.exchange_once(0), board.left())
    };
    let over_git = answers(over_git());
    assert_eq!(answers(over_a_server()), over_git);
    let (pushed, left, again, left_again) = over_git;
    for (answered, expected) in [(&pushed, Unknown), (&again, Unconfirmed)] {
        let Answered::Failed { publication, .. } = answered else {
            panic!("{answered:?}");
        };
        assert_eq!(*publication, Some(expected));
    }
    let marker = left.stores[0].marker.as_ref().unwrap();
    assert!(!marker.replaces.is_empty());
    assert_eq!(left_again.stores[0].marker.as_ref(), Some(marker));
}

#[test]
fn a_board_that_started_over_with_other_ids_can_be_joined() {
    let answers = |mut board: Published| {
        board.start_over_in(ObjectFormat::Sha256);
        let mut answers = Vec::new();
        for store in 0..STORES {
            answers.extend(board.rejoin(store));
            board.append(store);
            answers.push(board.exchange_once(store));
        }
        answers.extend([0, 1].map(|store| board.exchange_once(store)));
        (answers, board.left())
    };
    let over_git = answers(over_git());
    assert_eq!(answers(over_a_server()), over_git);
    over_git.1.assert_settled();
}

#[test]
fn a_board_whose_making_was_not_heard_of_can_be_joined() {
    let answers = |mut board: Published| -> Vec<Answered> {
        vec![board.make_unheard(0), board.make(0), board.join(0)]
    };
    let over_git = answers(nowhere_on_git());
    assert_eq!(answers(nowhere_on_a_server()), over_git);
    assert!(matches!(over_git[2], Answered::Joined { .. }));
}

#[test]
fn a_store_that_is_forgotten_and_joins_again_finds_everything() {
    let kept = [Append(0), Rejoin(0), Exchange(0), Append(1), Exchange(1)];
    let forgotten = [
        Exchange(0),
        Rejoin(0),
        Append(0),
        Exchange(0),
        Exchange(1),
        Exchange(2),
    ];
    agree_on(&[&kept[..], &forgotten].concat()).assert_settled();
    // A join records what it fetched, like a pull.
    let mut left = agree_on(&[Append(1), Exchange(1), Rejoin(0)]);
    let joined = left.stores.swap_remove(0);
    let recorded = joined.recorded.unwrap();
    assert!(recorded.keys().eq(joined.journals.keys()) && !recorded.is_empty());
}

#[test]
fn a_store_that_is_bound_anew_publishes_what_it_has() {
    let steps = [
        Append(0),
        Exchange(0),
        Append(0),
        LostOnTheWay(0),
        Rebind(0),
        Rejoin(0),
        Exchange(0),
        Exchange(1),
        Exchange(2),
    ];
    agree_on(&steps).assert_settled();
    // Until it has asked, nothing says that the new address holds what the old one did.
    let mut left = agree_on(&[Append(0), Exchange(0), Rebind(0)]);
    assert!(left.stores.swap_remove(0).recorded.unwrap().is_empty());
}

#[test]
fn a_board_tells_the_replicas_that_are_taken() {
    for mut board in [over_git(), over_a_server()] {
        for store in [0, 2] {
            board.append(store);
            board.exchange_once(store);
        }
        let told = board.replicas_taken(1, || board.roll_back());
        assert_eq!(told, [vec!["0", "2"], vec!["0"]]);
    }
}

#[test]
fn a_rekey_carries_a_store_to_a_new_replica() {
    let rekeyed = |mut board: Published| {
        board.post(0, "published");
        board.exchange_once(0);
        board.post(1, "from another store, and not fetched yet");
        board.exchange_once(1);
        board.post(0, "not published");
        let rekeyed = board.rekey(0).unwrap();
        for store in [0, 1, 2, 0] {
            board.exchange_once(store);
        }
        assert_eq!(rekeyed.completion, BoardRekeyCompletion::Complete);
        let moved = (rekeyed.reemitted.len(), rekeyed.quarantined.len());
        let told = (
            rekeyed.pulled,
            rekeyed.forks,
            rekeyed.warnings,
            rekeyed.rebuilt,
        );
        (moved, told, board.lines())
    };
    let over_git = rekeyed(over_git());
    assert_eq!(rekeyed(over_a_server()), over_git);
    assert_eq!(over_git.0, (1, 0));
    assert_eq!(over_git.2[0], over_git.2[1]);
    assert_eq!(over_git.2[0].values().sum::<usize>(), 3);
}

#[test]
fn generated_steps_leave_the_same_boards_over_git_and_over_a_server() {
    for seed in 1..=3 {
        let mut rng = fastrand::Rng::with_seed(seed);
        // What only a forgotten store and lost versions had would be gone.
        let forgets = seed % 2 == 0;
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
                14 if forgets => Rebind(store),
                14 => RollBack,
                _ if forgets => Rejoin(store),
                _ => match rng.u8(..4) {
                    0 => Delete,
                    1 => ReplacedByAnother,
                    2 => ReplacedMeanwhile(store),
                    _ => Restore,
                },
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
        agree_on(&steps).assert_settled();
    }
}
