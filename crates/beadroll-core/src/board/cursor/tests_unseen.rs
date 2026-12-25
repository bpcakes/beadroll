use super::tests::{DAY_MS, actor, id_at, open_ev, rep, replay_events as replay, retract_ev};
use super::tests_inbox::build_priority_fixture;
use super::*;
use crate::board::event::RetractState;

#[test]
fn count_thread_unseen_tracks_messages_and_standalone_asks_without_counting_own_writes() {
    let r = rep("aaaaaaaa");
    let now_ms = 12 * DAY_MS;
    let georg = BoardCaller::by_handle("georg").unwrap();
    let (
        [
            t_await,
            _t_mentioned,
            _t_replied,
            t_participated,
            _t_project,
            t_elsewhere,
        ],
        proj,
    ) = build_priority_fixture(now_ms);

    let mut cursor = BoardCursor::empty(&georg, now_ms);
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_await),
        ThreadUnseen {
            messages: 1,
            awaits: 1,
        }
    );
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_participated),
        ThreadUnseen {
            messages: 1,
            awaits: 0,
        }
    );

    let plan = plan_board_inbox_scoped(
        "main",
        &proj,
        &cursor,
        &georg,
        Some("beadroll"),
        InboxScope::Mine,
        InboxOptions::default(),
    );
    cursor.apply_delivery_delta(&proj, &georg, &plan.deltas["main"], now_ms);
    assert!(count_thread_unseen(&proj, &cursor, &georg, t_await).is_empty());
    assert!(count_thread_unseen(&proj, &cursor, &georg, t_participated).is_empty());
    assert_eq!(
        count_thread_unseen(&proj, &cursor, &georg, t_elsewhere),
        ThreadUnseen {
            messages: 1,
            awaits: 0,
        }
    );

    // Retracted root hides the thread from unseen counts.
    let retract_id = id_at(now_ms - 500, 77);
    let retracted_proj = replay(&[
        open_ev(
            t_elsewhere,
            r,
            vec![],
            actor("alice"),
            "random",
            "elsewhere",
        ),
        retract_ev(
            retract_id,
            r,
            vec![t_elsewhere],
            actor("alice"),
            t_elsewhere,
            RetractState::Retracted,
        ),
    ]);
    assert!(count_thread_unseen(&retracted_proj, &cursor, &georg, t_elsewhere).is_empty());
}
