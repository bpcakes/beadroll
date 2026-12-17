use beadroll_test_support::{Machine, json};

use super::fixtures::{lines, local_tracker};

#[track_caller]
fn check_count(machine: &Machine, filters: &[&str], expected: i64) {
    let count = machine.expect_json(std::iter::once("count").chain(filters.iter().copied()));
    assert_eq!(count, json!({"count": expected}), "{filters:?}");
    assert_eq!(
        count["count"],
        machine.list(filters)["total"],
        "{filters:?}"
    );
}

#[test]
fn empty_tracker_and_empty_selection_have_zero_total_and_no_groups() {
    let (_sandbox, a) = local_tracker("empty");
    let empty = |filters: &[&str]| {
        let mut args = vec!["count"];
        args.extend_from_slice(filters);
        assert_eq!(lines(&a, &args), ["0"]);
        assert_eq!(a.expect_json(&args), json!({"count": 0}));
        args.extend(["--by", "status"]);
        assert_eq!(lines(&a, &args), ["0 total"]);
        assert_eq!(a.expect_json(args), json!({"count": 0, "groups": []}));
    };
    empty(&[]);
    a.create("One");
    empty(&["-l", "missing"]);
}

#[test]
fn count_matches_list_across_status_hierarchy_uid_and_label_filters() {
    let (_sandbox, a) = local_tracker("filters");
    let epic = a.create_with("Release", &["-t", "epic", "-l", "area:cli"]);
    let child = a.create_with(
        "Fix display",
        &[
            "--parent",
            &epic,
            "-t",
            "bug",
            "-p",
            "1",
            "--assignee",
            "zoe",
            "-l",
            "waiting:review,area:cli",
        ],
    );
    a.create_with(
        "Fix docs",
        &["--parent", &child, "-l", "waiting:input,area:docs"],
    );
    a.create_with("Postpone", &["--parent", &epic, "-s", "deferred"]);
    a.create_with("Shipped", &["-s", "closed"]);
    a.create_with("Outside", &["-s", "blocked", "-l", "area:cli"]);
    let root = a.show(&epic);
    let uid = root["uid"].as_str().unwrap();
    let cases: &[(&[&str], i64)] = &[
        (&[], 4),
        (&["--all"], 6),
        (&["--deferred"], 5),
        (&["-a", "-s", "deferred,closed"], 2),
        (&["--subtree", &epic], 3),
        (&["--parent", &epic], 1),
        (&["--by-uid", "--subtree", uid, "-a"], 4),
        (&["--by-uid", "--parent", uid, "--deferred"], 2),
        (&["--by-uid", "--id", uid, "--id", uid], 1),
        (&["--id", &child, "--id", &epic], 2),
        (&["--title-contains", "fIX"], 2),
        (&["--type", "task,bug", "--max-priority", "1"], 1),
        (&["--assignee", "zoe", "-p", "P1"], 1),
        (&["-l", "waiting:*,area:cli"], 1),
        (&["--label-any", "waiting:inpu?,area:cli"], 4),
        (
            &[
                "--label-any",
                "waiting:*",
                "--label-any",
                "area:cli",
                "--exclude-label",
                "*:cli",
            ],
            1,
        ),
    ];
    for &(filters, expected) in cases {
        check_count(&a, filters, expected);
    }
    let page = a.list(&["--all", "--limit", "1", "--offset", "1"]);
    assert_eq!(page["total"], a.expect_json(["count", "--all"])["count"]);
    assert_eq!(page["issues"][0], a.list_all()["issues"][1]);
    assert_eq!(page["has_more"], json!(true));
    assert_eq!(
        a.expect_json(["count", "-l", "waiting:*", "--by", "label"]),
        json!({
            "count": 2,
            "groups": [
                {"key": "area:cli", "count": 1},
                {"key": "area:docs", "count": 1},
                {"key": "waiting:input", "count": 1},
                {"key": "waiting:review", "count": 1}
            ]
        })
    );
}

#[test]
fn count_filters_on_the_actor_and_unresolved_conflicts() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let mine = a.create("Mine");
    let other = a.create("Theirs");
    let disputed = a.create("Disputed");
    let text_disputed = a.create_with("Body conflict", &["-d", "base"]);
    a.create("Free");
    a.bead(["claim", &mine, "--actor", "me"]);
    a.bead(["claim", &other, "--actor", "peer"]);
    b.sync();
    a.bead(["update", &disputed, "-t", "bug", "--offline"]);
    b.bead(["update", &disputed, "-t", "feature", "--offline"]);
    a.bead(["update", &text_disputed, "-d", "left", "--offline"]);
    b.bead(["update", &text_disputed, "-d", "right", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    check_count(&a, &["--mine", "--actor", "me"], 1);
    check_count(&a, &["--mine", "--actor", "peer", "--id", &mine], 0);
    check_count(&a, &["--unclaimed"], 3);
    check_count(&a, &["--conflicted"], 2);
    check_count(&a, &["--conflicted", "--id", &disputed], 1);
    check_count(&a, &["--conflicted", "--id", &text_disputed], 1);

    a.list(&[]);
    let texts = a.store().join("projection-texts");
    std::fs::remove_file(&texts).unwrap();
    assert_eq!(
        a.expect_json(["count", "--conflicted"]),
        json!({"count": 2})
    );
    assert!(!texts.exists(), "count --conflicted needed issue texts");
}

#[test]
fn every_grouping_uses_sorted_outline_values_and_counts_distinct_issues() {
    let (_sandbox, a) = local_tracker("groups");
    a.create_with(
        "Zebra",
        &[
            "-l",
            "zeta,alpha",
            "-p",
            "4",
            "--assignee",
            "zoe",
            "-d",
            "body",
        ],
    );
    a.create_with(
        "Alpha",
        &[
            "-l",
            "alpha",
            "-t",
            "bug",
            "-s",
            "blocked",
            "--assignee",
            "amy",
        ],
    );
    a.create("Plain");
    a.list(&[]);
    let texts = a.store().join("projection-texts");
    std::fs::remove_file(&texts).unwrap();
    assert_eq!(lines(&a, &["count"]), ["3"]);
    assert_eq!(a.expect_json(["count"]), json!({"count": 3}));
    let cases = [
        (
            "status",
            vec!["3 total", "  1  blocked", "  2  open"],
            json!([{"key":"blocked","count":1},{"key":"open","count":2}]),
        ),
        (
            "type",
            vec!["3 total", "  1  bug", "  2  task"],
            json!([{"key":"bug","count":1},{"key":"task","count":2}]),
        ),
        (
            "priority",
            vec!["3 total", "  2  P2", "  1  P4"],
            json!([{"key":"P2","count":2},{"key":"P4","count":1}]),
        ),
        (
            "label",
            vec!["3 total", "  1  (unlabeled)", "  2  alpha", "  1  zeta"],
            json!([{"key":null,"count":1},{"key":"alpha","count":2},{"key":"zeta","count":1}]),
        ),
        (
            "assignee",
            vec!["3 total", "  1  (unassigned)", "  1  amy", "  1  zoe"],
            json!([{"key":null,"count":1},{"key":"amy","count":1},{"key":"zoe","count":1}]),
        ),
    ];
    for (field, human, groups) in cases {
        let args = ["count", "--by", field];
        assert_eq!(lines(&a, &args), human, "{field}");
        assert_eq!(
            a.expect_json(args),
            json!({"count": 3, "groups": groups}),
            "{field}"
        );
        assert!(!texts.exists(), "count --by {field} needed issue texts");
    }
    assert_eq!(
        a.expect_json(["count", "--assignee", "zoe", "--by", "assignee"]),
        json!({"count": 1, "groups": [{"key": "zoe", "count": 1}]})
    );
    assert!(!texts.exists(), "count --assignee needed issue texts");
}

#[test]
fn cleared_assignee_removed_labels_and_all_subtree_statuses_group_accurately() {
    let (_sandbox, a) = local_tracker("cleared");
    let epic = a.create_with("Root", &["-t", "epic"]);
    let edited = a.create_with(
        "Edited",
        &["--parent", &epic, "--assignee", "zoe", "-l", "temp"],
    );
    a.bead([
        "update",
        &edited,
        "--assignee",
        "",
        "--remove-label",
        "temp",
    ]);
    a.create_with("Deferred", &["--parent", &epic, "-s", "deferred"]);
    let done = a.create_with("Done", &["--parent", &epic]);
    a.bead(["close", &done, "-r", "shipped"]);
    let deleted = a.create_with("Dropped", &["--parent", &epic]);
    a.bead(["delete", &deleted, "-r", "duplicate"]);

    assert_eq!(
        a.expect_json(["count", "--subtree", &epic, "--all", "--by", "status"]),
        json!({
            "count": 5,
            "groups": [
                {"key": "closed", "count": 1},
                {"key": "deferred", "count": 1},
                {"key": "open", "count": 2},
                {"key": "tombstone", "count": 1}
            ]
        })
    );
    assert_eq!(
        lines(&a, &["count", "--id", &edited, "--by", "assignee"]),
        ["1 total", "  1  (unassigned)"]
    );
    assert_eq!(
        a.expect_json(["count", "--id", &edited, "--by", "assignee"]),
        json!({"count": 1, "groups": [{"key": null, "count": 1}]})
    );
    assert_eq!(
        lines(&a, &["count", "--id", &edited, "--by", "label"]),
        ["1 total", "  1  (unlabeled)"]
    );
    assert_eq!(
        a.expect_json(["count", "--id", &edited, "--by", "label"]),
        json!({"count": 1, "groups": [{"key": null, "count": 1}]})
    );
}

#[test]
fn sentinel_quoted_and_whitespace_keys_stay_distinct_in_human_and_json_output() {
    let (_sandbox, a) = local_tracker("distinct");
    a.create_with("Missing", &["-t", "(unassigned)"]);
    a.create_with(
        "Literal",
        &["-l", "(unlabeled)", "--assignee", "(unassigned)"],
    );
    a.create_with(
        "Quoted",
        &["-l", "'(unlabeled)'", "--assignee", "'(unassigned)'"],
    );
    a.create_with("Blank assignee", &["--assignee", " "]);

    assert_eq!(
        lines(&a, &["count", "--by", "label"]),
        [
            "4 total",
            "  2  (unlabeled)",
            "  1  \"'(unlabeled)'\"",
            "  1  '(unlabeled)'",
        ]
    );
    assert_eq!(
        a.expect_json(["count", "--by", "label"]),
        json!({
            "count": 4,
            "groups": [
                {"key": null, "count": 2},
                {"key": "'(unlabeled)'", "count": 1},
                {"key": "(unlabeled)", "count": 1}
            ]
        })
    );
    assert_eq!(
        lines(&a, &["count", "--by", "assignee"]),
        [
            "4 total",
            "  1  (unassigned)",
            "  1  ' '",
            "  1  \"'(unassigned)'\"",
            "  1  '(unassigned)'",
        ]
    );
    assert_eq!(
        a.expect_json(["count", "--by", "assignee"]),
        json!({
            "count": 4,
            "groups": [
                {"key": null, "count": 1},
                {"key": " ", "count": 1},
                {"key": "'(unassigned)'", "count": 1},
                {"key": "(unassigned)", "count": 1}
            ]
        })
    );
    assert_eq!(
        lines(&a, &["count", "--by", "type"]),
        ["4 total", "  1  (unassigned)", "  3  task"]
    );

    a.create_with("Tab", &["-l", "ctrl", "--assignee", "a\tb"]);
    a.create_with("Escaped", &["-l", "ctrl", "--assignee", r"a\x09b"]);
    assert_eq!(
        lines(&a, &["count", "-l", "ctrl", "--by", "assignee"]),
        ["2 total", r"  1  'a\tb'", r"  1  a\x09b"]
    );
    assert_eq!(
        a.expect_json(["count", "-l", "ctrl", "--by", "assignee"]),
        json!({
            "count": 2,
            "groups": [
                {"key": "a\tb", "count": 1},
                {"key": r"a\x09b", "count": 1}
            ]
        })
    );
}

#[test]
fn unpublished_events_do_not_add_output_to_the_total() {
    let (_sandbox, a) = crate::tracker("offline");
    a.bead(["create", "Pending", "--offline"]);
    assert!(a.list(&[])["unpublished"].as_i64().unwrap() > 0);
    let plain = a.run(["count"]);
    plain.assert_ok();
    assert_eq!(plain.stdout, "1\n");
    assert!(plain.stderr.is_empty());
    assert_eq!(a.expect_json(["count"]), json!({"count": 1}));
    assert_eq!(
        a.expect_json(["count", "--by", "status"]),
        json!({"count": 1, "groups": [{"key": "open", "count": 1}]})
    );
}

#[test]
fn count_rejects_unknown_grouping_and_invalid_filters() {
    let (_sandbox, a) = local_tracker("invalid");
    for args in [
        ["count", "--by", "owner"],
        ["count", "--status", "unknown"],
        ["count", "--label-any", ","],
    ] {
        let run = a.run_json(args);
        run.assert_exit(1).assert_error_code("VALIDATION");
        assert!(run.stdout.is_empty());
        assert!(run.stderr.contains(args[1]), "{run:?}");
    }
    for args in [
        &["count", "--mine", "--unclaimed"][..],
        &["count", "--by"],
        &["count", "--by", "label", "--by", "type"],
    ] {
        a.run_json(args).assert_exit(2).assert_error_code("USAGE");
    }
    let missing_before_json = a.run(["count", "--by", "--json"]);
    missing_before_json
        .assert_exit(2)
        .assert_error_code("USAGE");
    assert!(missing_before_json.stdout.is_empty());
}
