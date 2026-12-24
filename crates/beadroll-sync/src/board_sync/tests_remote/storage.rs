//! What a server that keeps its boards in storage can do, and git does not or does otherwise.

use beadroll_core::code::Code;

use super::board::{Answered, Published, STORES, over_a_server};
use super::server::{Damage, Fate};
use crate::board_sync::BoardPublication::{self, Unconfirmed, Unknown};
use crate::board_sync::UncertainResolution;

fn attempts(answered: &Answered) -> Option<u32> {
    match answered {
        Answered::Done { attempts, .. } => Some(*attempts),
        _ => None,
    }
}

fn failed(answered: &Answered) -> Option<(Code, BoardPublication)> {
    match answered {
        Answered::Failed {
            code, publication, ..
        } => Some((*code, (*publication)?)),
        _ => None,
    }
}

fn assert_settles(board: &Published) {
    for _ in 0..2 {
        for store in 0..STORES {
            let answered = board.exchange_once(store);
            assert!(matches!(answered, Answered::Done { .. }), "{answered:?}");
        }
    }
    board.left().assert_settled();
}

#[test]
fn what_a_server_could_not_store_stays_with_the_store() {
    let mut board = over_a_server();
    board.append(0);
    let answered = board.exchange_meeting(0, Fate::NotStored);
    assert_eq!(
        failed(&answered),
        Some((Code::RemoteUnreachable, Unconfirmed))
    );
    let left = board.left();
    assert!(left.stores[0].marker.is_none());
    assert!(left.published.unwrap().is_empty());
    assert_eq!(left.stores[0].journals.len(), 1);
    assert_settles(&board);
}

#[test]
fn a_replacement_that_is_delivered_twice_is_published_once() {
    let mut board = over_a_server();
    board.append(0);
    let before = board.server().versions().count();
    let answered = board.exchange_meeting(0, Fate::DeliveredTwice);
    assert_eq!(attempts(&answered), Some(1), "{answered:?}");
    assert!(board.left().stores[0].marker.is_none());
    // The other version, published between the deliveries, is still there on top of it.
    assert_eq!(board.server().versions().count(), before + 2);
    assert_settles(&board);
}

#[test]
fn damaged_content_reaches_no_journal() {
    for damage in [Damage::Missing, Damage::Garbled, Damage::OnTheWay] {
        let mut board = over_a_server();
        board.append(0);
        board.exchange_once(0);
        board.append(1);
        let before = board.left();

        board.server().damage(damage);
        let answered = board.exchange_once(1);
        assert_eq!(failed(&answered), Some((Code::RemoteDamaged, Unconfirmed)));
        let after = board.left();
        assert_eq!(after.stores[1].journals, before.stores[1].journals);
        assert_eq!(after.published, before.published);

        board.server().repair();
        assert_settles(&board);
    }
}

#[test]
fn a_store_does_not_confirm_what_only_it_has_left() {
    for damage in [Damage::Missing, Damage::Garbled] {
        let mut board = over_a_server();
        board.append(0);
        board.exchange_once(0);
        board.pull(&board.stores[1]).unwrap();
        board.append(1);
        board.server().damage(damage);
        // The first has nothing to publish, the second something else.
        for store in [0, 1] {
            let answered = board.exchange_once(store);
            assert_eq!(failed(&answered), Some((Code::RemoteDamaged, Unconfirmed)));
            // So that the store may not be forgotten.
            let recorded = board.left().stores[store].recorded.take();
            assert!(recorded.unwrap().is_empty());
        }
        board.server().repair();
        assert_settles(&board);
    }
}

#[test]
fn a_push_to_a_server_that_was_damaged_meanwhile_stays_on_record() {
    let mut board = over_a_server();
    board.append(0);
    board.exchange_once(0);
    board.append(0);
    let answered = board.exchange(&board.stores[0], None, || {
        board.server().damage(Damage::Missing);
    });
    assert_eq!(failed(&answered), Some((Code::RemoteDamaged, Unknown)));
    assert!(board.left().stores[0].marker.is_some());
    board.server().repair();
    assert_settles(&board);
}

#[test]
fn content_cleaned_up_during_a_fetch_is_not_damage() {
    let mut board = over_a_server();
    for _ in 0..2 {
        board.append(0);
        board.exchange_once(0);
    }
    board.server().answer_from_an_older_copy();
    let answered = board.exchange_once(1);
    assert_eq!(attempts(&answered), Some(1), "{answered:?}");
    assert_eq!(
        board.left().stores[1].journals,
        board.left().stores[0].journals
    );
}

#[test]
fn an_older_copy_does_not_answer_for_the_server() {
    let mut board = over_a_server();
    board.append(1);
    board.exchange_once(1);
    board.append(0);
    board.exchange_meeting(0, Fate::LostOnTheWay);
    // Judged by the version before the one it replaces, the push would seem unable to land.
    board.server().answer_from_an_older_copy();
    let pulled = board.pull(&board.stores[0]).unwrap();
    assert_eq!(pulled.uncertain, UncertainResolution::StillInFlight);
    assert!(board.left().stores[0].marker.is_some());

    board.server().let_the_held_up_arrive();
    let pulled = board.pull(&board.stores[0]).unwrap();
    assert_eq!(pulled.uncertain, UncertainResolution::AcceptedCleared);
    assert_settles(&board);

    board.append(0);
    board.server().answer_from_an_older_copy();
    let answered = board.exchange_once(0);
    assert_eq!(attempts(&answered), Some(1), "{answered:?}");
}

#[test]
fn a_replacement_delivered_twice_to_a_deleted_board_is_not_published() {
    let mut board = over_a_server();
    board.append(0);
    let mut deleted = None;
    board.server().fate = Fate::DeliveredTwice;
    let answered = board.exchange(&board.stores[0], None, || {
        deleted = deleted.take().or(board.server().delete());
    });
    assert_eq!(
        failed(&answered),
        Some((Code::ManifestMissing, Unconfirmed))
    );
    assert!(board.left().stores[0].marker.is_none());
    board.server().fate = Fate::Judged;
    board.server().restore(deleted.unwrap());
    assert_settles(&board);
}

#[test]
fn a_connection_lost_before_any_request_loses_no_events() {
    let mut board = over_a_server();
    for requests in 0.. {
        // Something to settle, something to fetch and something to publish.
        board.append(0);
        board.exchange_meeting(0, Fate::LostOnTheWay);
        board.append(1);
        board.exchange_once(1);
        board.append(0);

        board.server().cut_off_after(requests);
        let answered = board.exchange_once(0);
        let Some((code, publication)) = failed(&answered) else {
            // The board, two segments, whether it is current, the earlier push and the new one.
            assert_eq!(requests, 6, "{answered:?}");
            break;
        };
        let publishing = requests == 5;
        assert_eq!(code, Code::RemoteUnreachable);
        assert_eq!(publication, if publishing { Unknown } else { Unconfirmed });
        let store = board.left().stores.swap_remove(0);
        assert!(store.marker.is_some());
        // Until it has recorded what it fetched.
        assert_eq!(store.dirty, !publishing);
        assert_settles(&board);
    }
    assert_settles(&board);
}

#[test]
fn a_replacement_that_arrives_after_another_changes_nothing() {
    let mut board = over_a_server();
    board.append(0);
    board.exchange_meeting(0, Fate::LostOnTheWay);
    board.append(1);
    board.exchange_once(1);
    let before = board.left();
    let versions: Vec<_> = board.server().versions().collect();
    board.server().let_the_held_up_arrive();
    assert_eq!(board.left(), before);
    assert!(board.server().versions().eq(versions));
    assert_settles(&board);
}

#[test]
fn a_backup_restored_during_an_exchange_is_not_published_over() {
    let mut board = over_a_server();
    for store in [0, 1] {
        board.append(store);
        board.exchange_once(store);
    }
    board.append(0);
    board.append(2);
    let mut restored = false;
    let answered = board.exchange(&board.stores[0], None, || {
        if !std::mem::replace(&mut restored, true) {
            board.server().roll_back();
            board.exchange_once(2);
        }
    });
    assert_eq!(attempts(&answered), Some(2), "{answered:?}");
    let published = board.left().published.unwrap();
    assert!(published.keys().any(|path| path.starts_with("events/2/")));
    assert_settles(&board);
}

#[test]
fn another_board_at_the_same_address_is_not_taken_for_this_one() {
    let mut board = over_a_server();
    for store in [1, 0] {
        board.append(store);
        board.exchange_once(store);
    }
    board.append(1);
    let before = board.left();
    assert!(!before.stores[1].recorded.as_ref().unwrap().is_empty());
    board.server().hold_another_board();
    let answered = board.exchange_once(1);
    assert_eq!(
        failed(&answered),
        Some((Code::WorkspaceMismatch, Unconfirmed))
    );
    let after = board.left();
    assert_eq!(after.stores[1].journals, before.stores[1].journals);
    assert_eq!(after.published, before.published);
    // So that the store may not be forgotten.
    assert!(after.stores[1].recorded.as_ref().unwrap().is_empty());
}
