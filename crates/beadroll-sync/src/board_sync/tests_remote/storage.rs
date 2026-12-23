//! What a server that keeps its boards in storage can do, and git does not or does otherwise.

use beadroll_core::code::Code;

use super::server::{Damage, Fate};
use super::{Answered, Published, over_a_server};
use crate::board_sync::BoardPublication;

const UNCONFIRMED: Option<BoardPublication> = Some(BoardPublication::Unconfirmed);

fn attempts(answered: &Answered) -> Option<u32> {
    match answered {
        Answered::Done { attempts, .. } => *attempts,
        _ => None,
    }
}

/// Every store has every event, and so has the server.
fn assert_all_agree(board: &Published) {
    for _ in 0..2 {
        for store in 0..3 {
            let answered = board.exchange_once(store);
            assert!(matches!(answered, Answered::Done { .. }), "{answered:?}");
        }
    }
    let left = board.left();
    for store in &left.stores {
        assert_eq!(store.journals, left.stores[0].journals);
        assert!(!store.unsettled && !store.dirty);
        let recorded = store.recorded.as_ref().unwrap();
        let recorded = recorded.iter().map(|(path, digest)| (path, &digest.oid));
        assert!(recorded.eq(left.published.as_ref().unwrap()));
    }
}

#[test]
fn what_a_server_could_not_store_stays_with_the_store() {
    let mut board = over_a_server();
    board.append(0);
    let answered = board.exchange_meeting(0, Fate::NotStored);
    assert_eq!(
        answered,
        Answered::Failed(Code::RemoteUnreachable, UNCONFIRMED)
    );
    let left = board.left();
    assert!(!left.stores[0].unsettled);
    assert!(left.published.unwrap().is_empty());
    assert_eq!(left.stores[0].journals.len(), 1);
    assert_all_agree(&board);
}

#[test]
fn a_replacement_that_is_delivered_twice_is_published_once() {
    let mut board = over_a_server();
    board.append(0);
    let answered = board.exchange_meeting(0, Fate::DeliveredTwice);
    assert_eq!(attempts(&answered), Some(1), "{answered:?}");
    assert!(!board.left().stores[0].unsettled);
    assert_all_agree(&board);
}

#[test]
fn missing_or_garbled_content_reaches_no_journal() {
    for damage in [Damage::Missing, Damage::Garbled] {
        let mut board = over_a_server();
        board.append(0);
        board.exchange_once(0);
        board.append(1);
        let before = board.left();

        board.server().damage(damage);
        let answered = board.exchange_once(1);
        assert_eq!(answered, Answered::Failed(Code::RemoteDamaged, UNCONFIRMED));
        let after = board.left();
        assert_eq!(after.stores[1].journals, before.stores[1].journals);
        assert_eq!(after.published, before.published);
        // Nothing that the damaged server holds excuses forgetting the store.
        assert!(after.stores[1].recorded.as_ref().unwrap().is_empty());

        board.server().repair();
        assert_all_agree(&board);
    }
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
fn an_answer_from_an_older_copy_loses_no_events() {
    let mut board = over_a_server();
    board.append(0);
    board.exchange_once(0);
    board.server().answer_from_an_older_copy();
    // The same content on top of the same version is the version already published.
    let answered = board.exchange_once(0);
    assert_eq!(attempts(&answered), Some(1), "{answered:?}");

    board.append(1);
    board.exchange_once(1);
    board.append(0);
    board.server().answer_from_an_older_copy();
    let answered = board.exchange_once(0);
    assert_eq!(attempts(&answered), Some(2), "{answered:?}");
    assert_all_agree(&board);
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
    assert_all_agree(&board);
}
