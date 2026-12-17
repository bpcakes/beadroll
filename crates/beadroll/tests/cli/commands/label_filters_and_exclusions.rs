use beadroll_test_support::{Json, Machine, git, json, json_find, json_ids, json_line};

use super::fixtures::local_tracker;

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

fn sorted_refs(ids: &[&str]) -> Vec<String> {
    sorted(ids.iter().map(|id| (*id).to_owned()).collect())
}

fn write_config(machine: &Machine, body: &Json) {
    let path = machine.checkout().join(".beadroll.json");
    std::fs::write(&path, format!("{}\n", json_line(body))).expect("write .beadroll.json");
}

#[test]
fn wildcard_and_label_any_filters_work_consistently_across_list_ready_search_and_claim_next() {
    let (_sandbox, a) = crate::tracker("label-filters");
    let wait_owner = a.create_with(
        "Signal waiting on owner",
        &["-p", "1", "-l", "waiting:owner,area:cli,p1"],
    );
    let wait_client = a.create_with(
        "Signal waiting on client",
        &["-p", "2", "-l", "waiting:client,area:core,p2"],
    );
    let review_owner = a.create_with(
        "Signal in owner review",
        &["-p", "3", "-l", "review:owner,area:cli,p10"],
    );
    let plain = a.create_with("Signal plain task", &["-p", "4", "-l", "ready"]);

    let list_ids = |args: &[&str]| sorted(json_ids(&a.list(args)["issues"]));
    let ready_ids = |args: &[&str]| {
        let argv: Vec<&str> = std::iter::once("ready")
            .chain(args.iter().copied())
            .collect();
        sorted(json_ids(&a.expect_json(argv)))
    };
    let search_ids = |args: &[&str]| {
        let argv: Vec<&str> = ["search", "signal"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        sorted(json_ids(&a.expect_json(argv)))
    };

    let cases: [(&[&str], &[&str]); 11] = [
        (&["-l", "waiting:*"], &[&wait_owner, &wait_client]),
        (&["-l", "*:owner"], &[&wait_owner, &review_owner]),
        (&["-l", "p?"], &[&wait_owner, &wait_client]),
        (&["-l", "waiting:*,area:cli"], &[&wait_owner]),
        (&["-l", "waiting:*", "-l", "area:cli"], &[&wait_owner]),
        (
            &["--label-any", "waiting:client,ready"],
            &[&wait_client, &plain],
        ),
        (
            &["--label-any", "waiting:*", "--label-any", "ready"],
            &[&wait_owner, &wait_client, &plain],
        ),
        (
            &["-l", "area:cli", "--label-any", "waiting:*,review:*"],
            &[&wait_owner, &review_owner],
        ),
        (&["--exclude-label", "waiting:*"], &[&review_owner, &plain]),
        (&["--exclude-label", "waiting:*,review:*"], &[&plain]),
        (
            &[
                "--label-any",
                "waiting:*,review:*",
                "--exclude-label",
                "*:owner",
            ],
            &[&wait_client],
        ),
    ];
    for (args, expected) in cases {
        let expected = sorted_refs(expected);
        assert_eq!(list_ids(args), expected, "list {args:?}");
        assert_eq!(ready_ids(args), expected, "ready {args:?}");
        assert_eq!(search_ids(args), expected, "search {args:?}");
    }

    let claimed = a.expect_json([
        "claim",
        "--next",
        "--label-any",
        "waiting:*,ready",
        "--exclude-label",
        "*:owner",
    ]);
    assert_eq!(json_ids(&claimed), [wait_client.as_str()]);

    let claimed_second = a.expect_json([
        "claim",
        "--next",
        "-l",
        "area:*",
        "--label-any",
        "review:*",
        "--label-any",
        "waiting:client",
    ]);
    assert_eq!(json_ids(&claimed_second), [review_owner.as_str()]);
}

struct ExcludedFixture {
    waiting_one: String,
    waiting_two: String,
    active: String,
    blocked_waiting: String,
}

fn setup_ready_exclusions(machine: &Machine) -> ExcludedFixture {
    let waiting_one = machine.create_with("Waiting on owner", &["-p", "0", "-l", "waiting:owner"]);
    let waiting_two =
        machine.create_with("Waiting on client", &["-p", "1", "-l", "waiting:client"]);
    let active = machine.create_with("Actionable task", &["-p", "2", "-l", "backend"]);
    let blocked_waiting = machine.create_with(
        "Blocked and waiting",
        &[
            "-p",
            "0",
            "-l",
            "waiting:vendor",
            "--deps",
            &format!("blocks:{active}"),
        ],
    );
    let closed_waiting = machine.create_with("Closed and waiting", &["-l", "waiting:done"]);
    machine.bead(["close", &closed_waiting, "-r", "finished"]);
    write_config(machine, &json!({ "ready_exclude_labels": ["waiting:*"] }));
    ExcludedFixture {
        waiting_one,
        waiting_two,
        active,
        blocked_waiting,
    }
}

#[test]
fn ready_exclude_labels_visibly_reports_hidden_work_and_honors_include_excluded() {
    let (_sandbox, a) = crate::tracker("ready-exclude");
    let fx = setup_ready_exclusions(&a);

    let ready_json = a.expect_json(["ready"]);
    assert_eq!(json_ids(&ready_json["issues"]), [fx.active.as_str()]);
    assert_eq!(ready_json["excluded_count"].as_i64(), Some(2));
    assert_eq!(ready_json["excluded_labels"], json!(["waiting:*"]));

    let projected = a.expect_json(["ready", "--fields", "id,title"]);
    assert_eq!(projected["excluded_count"].as_i64(), Some(2));
    assert_eq!(projected["excluded_labels"], json!(["waiting:*"]));
    let row = projected["issues"][0].as_object().expect("projected row");
    assert_eq!(
        row.keys().map(String::as_str).collect::<Vec<_>>(),
        ["id", "title"]
    );

    let ready_human = a.run(["ready"]);
    ready_human.assert_ok();
    assert!(ready_human.stdout.contains(&fx.active));
    assert!(!ready_human.stdout.contains(&fx.waiting_one));
    assert!(!ready_human.stdout.contains(&fx.waiting_two));
    assert!(
        ready_human
            .stdout
            .contains("2 ready issues excluded by config (--include-excluded shows them)"),
        "{}",
        ready_human.stdout
    );

    let ready_override = a.expect_json(["ready", "--include-excluded"]);
    assert_eq!(
        sorted(json_ids(&ready_override["issues"])),
        sorted_refs(&[&fx.waiting_one, &fx.waiting_two, &fx.active])
    );
    assert_eq!(ready_override["excluded_count"].as_i64(), Some(0));
    assert_eq!(ready_override["excluded_labels"], json!([]));

    let override_with_cli_exclude = a.expect_json([
        "ready",
        "--include-excluded",
        "--exclude-label",
        "waiting:client",
    ]);
    assert_eq!(
        sorted(json_ids(&override_with_cli_exclude["issues"])),
        sorted_refs(&[&fx.waiting_one, &fx.active])
    );
}

#[test]
fn prime_and_claim_next_honor_ready_exclude_labels_and_report_hidden_counts() {
    let (_sandbox, a) = crate::tracker("prime-next-exclude");
    let fx = setup_ready_exclusions(&a);

    let prime_json = a.expect_json(["prime"]);
    assert_eq!(prime_json["ready_count"].as_i64(), Some(1));
    assert_eq!(prime_json["ready_excluded_count"].as_i64(), Some(2));
    assert_eq!(prime_json["ready_exclude_labels"], json!(["waiting:*"]));
    assert_eq!(json_ids(&prime_json["top_ready"]), [fx.active.as_str()]);

    let prime_human = a.run(["prime", "--compact"]);
    prime_human.assert_ok();
    assert!(
        prime_human
            .stdout
            .contains("1 ready (2 excluded by config; --include-excluded)"),
        "{}",
        prime_human.stdout
    );

    let prime_override = a.expect_json(["prime", "--include-excluded"]);
    assert_eq!(prime_override["ready_count"].as_i64(), Some(3));
    assert_eq!(prime_override["ready_excluded_count"].as_i64(), Some(0));
    assert_eq!(prime_override["ready_exclude_labels"], json!([]));

    let next_claimed = a.expect_json(["claim", "--next"]);
    assert_eq!(json_ids(&next_claimed), [fx.active.as_str()]);

    let ready_none_human = a.run(["ready"]);
    ready_none_human.assert_ok();
    assert_eq!(
        ready_none_human.stdout.trim_end(),
        "Nothing is ready: 1 blocked (bead blocked), 1 held (bead claims), 2 excluded by config \
         (--include-excluded)"
    );
    let ready_none_json = a.expect_json(["ready"]);
    assert_eq!(ready_none_json["issues"], json!([]));
    assert_eq!(ready_none_json["excluded_count"].as_i64(), Some(2));

    let next_none_human = a.run(["claim", "--next"]);
    next_none_human.assert_ok();
    assert_eq!(next_none_human.stdout, ready_none_human.stdout);
    let next_none_json = a.expect_json(["claim", "--next"]);
    assert_eq!(next_none_json["issues"], json!([]));
    assert_eq!(next_none_json["excluded_count"].as_i64(), Some(2));
    assert_eq!(next_none_json["excluded_labels"], json!(["waiting:*"]));

    let next_override = a.expect_json(["claim", "--next", "--include-excluded"]);
    assert_eq!(json_ids(&next_override), [fx.waiting_one.as_str()]);
    assert!(a.show(&fx.blocked_waiting).get("claim").is_none());
}

#[test]
fn claim_next_reports_both_landed_and_config_excluded_when_nothing_unexcluded_is_unmerged() {
    let (_sandbox, a) = crate::tracker("landed-and-excluded");
    let landed = a.create_with("Already landed task", &["-p", "1"]);
    let waiting = a.create_with("Waiting task", &["-p", "0", "-l", "waiting:owner"]);

    git(["checkout", "-q", "-b", "feat/landed"], Some(a.checkout()));
    a.bead(["claim", &landed]);
    super::fixtures::empty_commit(a.checkout(), "landed commit");
    a.bead(["release", &landed, "-r", "done"]);
    git(["checkout", "-q", "main"], Some(a.checkout()));
    git(
        [
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "merge landed",
            "feat/landed",
        ],
        Some(a.checkout()),
    );

    write_config(&a, &json!({ "ready_exclude_labels": ["waiting:*"] }));

    let next_human = a.run(["claim", "--next"]);
    next_human.assert_ok();
    assert!(
        next_human.stdout.contains("1 already merged into main")
            && next_human
                .stdout
                .contains("1 excluded by config (--include-excluded)"),
        "{}",
        next_human.stdout
    );
    let next_json = a.expect_json(["claim", "--next"]);
    assert_eq!(next_json["issues"], json!([]));
    assert_eq!(next_json["excluded_count"].as_i64(), Some(1));
    assert_eq!(next_json["excluded_labels"], json!(["waiting:*"]));
    assert!(a.show(&waiting).get("claim").is_none());
}

#[test]
fn invalid_ready_exclude_and_lint_dimension_config_fails_with_config_error() {
    let (_sandbox, a) = local_tracker("bad-config");
    for bad in [
        json!({ "ready_exclude_labels": "waiting:*" }),
        json!({ "ready_exclude_labels": [""] }),
        json!({ "lint_closed_dimensions": ["waiting:owner"] }),
        json!({ "lint_closed_dimensions": [123] }),
    ] {
        write_config(&a, &bad);
        let run = a.run_json(["ready"]);
        run.assert_exit(1).assert_error_code("CONFIG");
    }
}

#[test]
fn schema_exposes_label_any_include_excluded_and_set_state() {
    let sandbox = crate::sandbox();
    let schema = sandbox.cmd(["schema"]).expect_json();
    let args = |cmd: &str| &json_find(&schema["commands"], "name", cmd)["args"];

    for cmd in ["list", "ready", "search", "claim"] {
        let label_any = json_find(args(cmd), "name", "label_any");
        assert_eq!(label_any["type"].as_str(), Some("string"), "{cmd}");
        assert_eq!(label_any["action"].as_str(), Some("append"), "{cmd}");
    }
    for cmd in ["ready", "claim", "prime"] {
        let include = json_find(args(cmd), "name", "include_excluded");
        assert_eq!(include["type"].as_str(), Some("boolean"), "{cmd}");
    }
    let set_state = args("set-state");
    assert_eq!(
        json_find(set_state, "name", "id")["required"],
        Json::Bool(true)
    );
    assert_eq!(
        json_find(set_state, "name", "state")["required"],
        Json::Bool(true)
    );
    assert_eq!(
        json_find(set_state, "name", "reason")["required"],
        Json::Bool(false)
    );
}
