use beadroll_test_support::store::{Arrival, MergeWindow};
use beadroll_test_support::{Gate, beside};

fn check_change(arrival: Arrival) {
    let pair = MergeWindow::new(
        crate::sandbox(),
        crate::rust_only,
        ["first", "second", "third"],
    );
    let (written, write) = pair.prepare(arrival);
    let window = Gate::new(&pair.sandbox, "window");
    let (claimed, copied) = beside(
        || {
            pair.a
                .cmd(["claim", &pair.keys[0], "--json"])
                .failpoints(&window.at("ownership.before-transaction"))
                .run()
        },
        |finished| window.meet(finished, write),
    );
    assert!(copied.is_some(), "the claim never reached the window");
    claimed.assert_ok();
    assert!(pair.a.show(&pair.keys[0]).get("claim").is_some());
    pair.assert_cause(&written);
}

#[test]
fn a_claim_builds_on_a_segment_written_between_its_merge_and_its_transaction() {
    check_change(Arrival::NewSegment);
}

#[test]
fn a_claim_builds_on_an_event_appended_to_a_segment_it_has() {
    check_change(Arrival::AppendedEvent);
}

#[test]
fn a_claim_builds_on_an_attempt_file_written_between_its_merge_and_its_transaction() {
    check_change(Arrival::FirstAttempt);
}

#[test]
fn a_claim_builds_on_an_attempt_file_added_to_a_claims_directory_it_has() {
    check_change(Arrival::AdditionalAttempt);
}
