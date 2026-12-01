use super::round::AfterError;
use super::{ROUNDS, Rebuild, RenameBaseline, SyncReport, longest_pause};
use crate::Error;

/// B02: the bound doubles from 100 ms, then stays at two seconds for every remaining round.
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

/// B02: the public pause's zero and extreme attempt inputs retain their bounded calculation.
#[test]
fn pause_bound_handles_zero_and_extreme_attempts() {
    assert_eq!(longest_pause(0), longest_pause(1));
    for attempt in [24, 32, 33, u32::MAX] {
        assert_eq!(longest_pause(attempt), 2.0, "attempt {attempt}");
    }
}

/// Rebuild spends its single allowance once across damage errors and leaves other errors untouched.
#[test]
fn rebuild_allowance_is_spent_once_for_damage() {
    let damage = Error::SyncRepoDamaged("corrupt".to_owned());
    let mismatch = Error::WorkspaceMismatch {
        message: "other".to_owned(),
        found: beadroll_core::json::Value::from("b"),
    };
    let mut rebuild = Rebuild::Available;
    assert!(!rebuild.consume_for_damage(&mismatch));
    assert_eq!(rebuild, Rebuild::Available);
    assert!(matches!(
        rebuild.after_error(1, &mismatch),
        AfterError::ConsiderAdoption
    ));
    assert!(matches!(
        rebuild.after_error(2, &mismatch),
        AfterError::Stop
    ));
    assert!(matches!(
        rebuild.after_error(1, &damage),
        AfterError::Rebuild
    ));
    assert_eq!(rebuild, Rebuild::Used);
    assert!(!rebuild.consume_for_damage(&damage));
    assert!(matches!(rebuild.after_error(2, &damage), AfterError::Stop));
}

/// Non-reporting baselines never request an initial projection; reporting baselines start pending.
#[test]
fn rename_baseline_starts_according_to_sync_report() {
    let skip = RenameBaseline::for_report(SyncReport::Skip);
    assert!(!skip.needs_initial_projection());
    assert!(!skip.is_captured());

    let collect = RenameBaseline::for_report(SyncReport::Collect);
    assert!(collect.needs_initial_projection());
    assert!(!collect.is_captured());
}
