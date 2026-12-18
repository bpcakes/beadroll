use beadroll_test_support::{Json, json_id, json_ids};

#[test]
fn stale_uses_issue_updates_and_only_lists_open_or_in_progress_work_oldest_first() {
    let (sandbox, a) = crate::this_build_tracker("inactive");
    let aged = |title: &str, status: &str| {
        json_id(
            &a.cmd(["create", title, "-s", status])
                .failpoints("clock@always=offset(-9d)")
                .expect_json(),
        )
    };
    let old = aged("old", "open");
    let recent = aged("recent", "open");
    let held = aged("held", "open");
    a.cmd(["claim", &held])
        .failpoints("clock@always=offset(-7d)")
        .expect_json();
    a.bead(["comments", "add", &recent, "new activity"]);
    for status in ["deferred", "blocked", "closed"] {
        aged(status, status);
    }
    let gone = aged("gone", "open");
    a.cmd(["delete", &gone])
        .failpoints("clock@always=offset(-8d)")
        .expect_json();
    let tip = sandbox.journal_tip();
    let before = a.expect_json(["snapshot"])["frontier"].clone();

    let stale = a.expect_json(["stale", "--days", "7"]);
    assert_eq!(stale["count"].as_i64(), Some(2));
    assert_eq!(json_ids(&stale["issues"]), [old.as_str(), held.as_str()]);
    assert_eq!(stale["issues"][0]["idle_days"].as_i64(), Some(9));
    assert_eq!(stale["issues"][1]["idle_days"].as_i64(), Some(7));
    assert_eq!(stale["issues"][1]["status"].as_str(), Some("in_progress"));
    assert_eq!(
        stale["issues"][1]["updated_at"],
        a.show(&held)["updated_at"]
    );
    let human = a.run(["stale", "--days", "8"]);
    human.assert_ok();
    assert!(human.stdout.contains(&old) && human.stdout.contains("9d"));
    assert!(!human.stdout.contains(&held));
    assert_eq!(
        a.expect_json(["stale", "--days", "999"])["issues"],
        Json::Array(Vec::new())
    );
    assert_eq!(
        a.expect_json(["stale", "--days", "0"])["count"].as_i64(),
        Some(3)
    );
    assert_eq!(sandbox.journal_tip(), tip);
    assert_eq!(a.expect_json(["snapshot"])["frontier"], before);
}

#[test]
fn stale_clamps_future_timestamps_to_zero_idle_days() {
    let (_sandbox, a) = crate::this_build_tracker("skewed");
    let ahead = json_id(
        &a.cmd(["create", "ahead of local clock"])
            .failpoints("clock@always=offset(+10m)")
            .expect_json(),
    );
    let zero = a.expect_json(["stale", "--days", "0"]);
    assert_eq!(json_ids(&zero["issues"]), [ahead.as_str()]);
    assert_eq!(zero["issues"][0]["idle_days"].as_i64(), Some(0));
    let one = a.expect_json(["stale", "--days", "1"]);
    assert_eq!(one["count"].as_i64(), Some(0));
}

#[test]
fn stale_requires_a_nonnegative_integer_day_count() {
    let (_sandbox, a) = crate::this_build_tracker("days");
    a.run_json(["stale"])
        .assert_exit(2)
        .assert_error_code("USAGE");
    a.run_json(["stale", "--days", "-1"])
        .assert_error_code("VALIDATION");
    a.run_json(["stale", "--days", "two"])
        .assert_error_code("USAGE");
    let max = i128::MAX.to_string();
    let result = a.expect_json(["stale", "--days", &max]);
    assert_eq!(result["count"].as_i64(), Some(0));
}
