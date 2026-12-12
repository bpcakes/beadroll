use super::round::{AfterError, Remedies};
use super::{ROUNDS, Rebuild, RenameBaseline, SyncReport, longest_pause};
use crate::Error;

fn damage() -> Error {
    Error::SyncRepoDamaged("corrupt".to_owned())
}

fn mismatch() -> Error {
    Error::WorkspaceMismatch {
        message: "other".to_owned(),
        found: beadroll_core::json::Value::from("b"),
    }
}

#[test]
fn pause_bound_doubles_then_stays_capped() {
    for (attempt, expected_ms) in [(1, 100), (2, 200), (3, 400), (4, 800), (5, 1600)] {
        let bound = std::time::Duration::from_secs_f64(longest_pause(attempt));
        assert_eq!(bound, std::time::Duration::from_millis(expected_ms));
    }
    for attempt in 6..=ROUNDS {
        assert_eq!(longest_pause(attempt), 2.0, "attempt {attempt}");
    }
}

#[test]
fn pause_bound_handles_zero_and_extreme_attempts() {
    assert_eq!(longest_pause(0), longest_pause(1));
    for attempt in [24, 32, 33, u32::MAX] {
        assert_eq!(longest_pause(attempt), 2.0, "attempt {attempt}");
    }
}

#[test]
fn rebuild_allowance_is_spent_once_for_damage() {
    let mut rebuild = Rebuild::Available;
    assert!(!rebuild.consume_for_damage(&mismatch()));
    assert_eq!(rebuild, Rebuild::Available);
    assert!(rebuild.consume_for_damage(&damage()));
    assert_eq!(rebuild, Rebuild::Used);
    assert!(!rebuild.consume_for_damage(&damage()));

    let mut remedies = Remedies::untried();
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_ne!(remedies.after_error(&damage()), AfterError::Rebuild);
}

#[test]
fn a_round_spent_rebuilding_leaves_adoption_to_the_next_error() {
    let mut remedies = Remedies::untried();
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(
        remedies.after_error(&mismatch()),
        AfterError::ConsiderAdoption
    );
}

#[test]
fn an_error_after_a_round_that_exchanged_stops_without_adoption() {
    let mut remedies = Remedies::untried();
    remedies.after_exchange();
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);

    let mut rebuilt_later = Remedies::untried();
    rebuilt_later.after_exchange();
    assert_eq!(rebuilt_later.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(rebuilt_later.after_error(&mismatch()), AfterError::Stop);
}

#[test]
fn adoption_is_considered_at_most_once() {
    let mut remedies = Remedies::untried();
    assert_eq!(
        remedies.after_error(&mismatch()),
        AfterError::ConsiderAdoption
    );
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);
    assert_eq!(remedies.after_error(&damage()), AfterError::Rebuild);
    assert_eq!(remedies.after_error(&mismatch()), AfterError::Stop);
}

#[test]
fn rename_baseline_starts_according_to_sync_report() {
    let skip = RenameBaseline::for_report(SyncReport::Skip);
    assert!(!skip.needs_initial_projection());
    assert!(!skip.is_captured());

    let collect = RenameBaseline::for_report(SyncReport::Collect);
    assert!(collect.needs_initial_projection());
    assert!(!collect.is_captured());
}
