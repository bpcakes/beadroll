use beadroll_test_support::{Json, Machine, git, json, json_line, sync_in_order};

use super::fixtures::{local_tracker, ops, validation_errors};

fn write_config(machine: &Machine, body: &Json) {
    let path = machine.checkout().join(".beadroll.json");
    std::fs::write(&path, format!("{}\n", json_line(body))).expect("write .beadroll.json");
}

fn remote_commit_count(origin: &std::path::Path) -> usize {
    git(["rev-list", "--count", "refs/beads/journal"], Some(origin))
        .trim()
        .parse()
        .expect("commit count")
}

#[test]
fn set_state_atomically_replaces_dimension_adds_comment_and_publishes_once() {
    let (sandbox, a) = crate::tracker("set-state-atomic");
    let id = a.create_with(
        "Deploy release",
        &[
            "--acceptance",
            "verified in prod",
            "-l",
            "area:ops,waiting:owner,waiting:legacy",
        ],
    );
    let commits_before = remote_commit_count(sandbox.origin());

    let updated = a.expect_json([
        "set-state",
        &id,
        "waiting=client",
        "-r",
        "awaiting client sign-off",
    ]);
    let commits_after = remote_commit_count(sandbox.origin());
    assert_eq!(
        commits_after,
        commits_before + 1,
        "set-state must publish label_remove + label_add + comment in one publish"
    );
    assert_eq!(updated["dimension"].as_str(), Some("waiting"));
    assert_eq!(updated["value"].as_str(), Some("client"));
    assert_eq!(
        updated["removed"],
        json!(["waiting:legacy", "waiting:owner"])
    );
    assert_eq!(updated["added"].as_str(), Some("waiting:client"));
    assert_eq!(updated["labels"], json!(["area:ops", "waiting:client"]));
    let comments = updated["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 1);
    assert_eq!(
        comments[0]["text"].as_str(),
        Some("awaiting client sign-off")
    );

    let history = ops(&a, &id);
    assert!(!history.iter().any(|op| op == "label_set"), "{history:?}");
    assert_eq!(
        &history[history.len() - 3..],
        ["label_add", "label_remove", "comment"]
    );
}

#[test]
fn set_state_is_idempotent_and_clears_dimension_on_empty_value() {
    let (sandbox, a) = crate::tracker("set-state-clear");
    let id = a.create_with(
        "Deploy release",
        &["--acceptance", "verified", "-l", "area:ops,waiting:client"],
    );
    let unchanged_commits = remote_commit_count(sandbox.origin());
    let unchanged = a.expect_json(["set-state", &id, "waiting=client"]);
    assert_eq!(remote_commit_count(sandbox.origin()), unchanged_commits);
    assert!(unchanged["unchanged"].as_str().is_some(), "{unchanged:?}");
    assert_eq!(unchanged["removed"], json!([]));
    assert!(unchanged.get("added").is_none(), "{unchanged:?}");

    let cleared = a.expect_json(["set-state", &id, "waiting=", "-r", "client signed off"]);
    assert_eq!(cleared["dimension"].as_str(), Some("waiting"));
    assert_eq!(cleared["value"], Json::Null);
    assert_eq!(cleared["removed"], json!(["waiting:client"]));
    assert!(cleared.get("added").is_none(), "{cleared:?}");
    assert_eq!(cleared["labels"], json!(["area:ops"]));
    assert_eq!(cleared["comments"].as_array().map(<[_]>::len), Some(1));
}

#[test]
fn set_state_preserves_concurrent_unrelated_labels_and_keeps_conflicting_dimension_values() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let id = a.create_with(
        "Shared issue",
        &["--acceptance", "done", "-l", "waiting:owner,core"],
    );
    sync_in_order(&[&a, &b]);

    a.bead(["set-state", &id, "waiting=client", "--offline"]);
    b.bead(["update", &id, "--add-label", "urgent", "--offline"]);
    b.bead(["set-state", &id, "waiting=release", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let labels_a = a.show(&id)["labels"].clone();
    let labels_b = b.show(&id)["labels"].clone();
    assert_eq!(labels_a, labels_b);
    assert_eq!(
        labels_a,
        json!(["core", "urgent", "waiting:client", "waiting:release"]),
        "concurrent unrelated label and both conflicting dimension values must be kept"
    );

    let lint = a.expect_json(["lint"]);
    assert_eq!(lint["count"].as_i64(), Some(1), "{lint:?}");
    let finding = &lint["findings"][0];
    assert_eq!(finding["id"].as_str(), Some(id.as_str()));
    assert_eq!(finding["kind"].as_str(), Some("multi_value_dimension"));
    assert_eq!(finding["dimension"].as_str(), Some("waiting"));
    assert_eq!(
        finding["labels"],
        json!(["waiting:client", "waiting:release"])
    );
    assert!(
        finding["problem"]
            .as_str()
            .is_some_and(|p| p.contains("multiple values for dimension 'waiting'")),
        "{finding:?}"
    );

    a.bead(["set-state", &id, "waiting=release"]);
    assert_eq!(
        a.show(&id)["labels"],
        json!(["core", "urgent", "waiting:release"])
    );
    let clean = a.expect_json(["lint"]);
    assert_eq!(clean["count"].as_i64(), Some(0), "{clean:?}");
}

#[test]
fn concurrent_resolution_of_dimension_drift_preserves_both_choices() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let id = a.create_with(
        "Drifted issue",
        &["--acceptance", "done", "-l", "waiting:client,waiting:owner"],
    );
    sync_in_order(&[&a, &b]);

    a.bead(["set-state", &id, "waiting=client", "--offline"]);
    b.bead(["set-state", &id, "waiting=owner", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    assert_eq!(
        a.show(&id)["labels"],
        json!(["waiting:client", "waiting:owner"]),
        "concurrent resolution of drift must keep both chosen values rather than erasing both"
    );
    assert_eq!(a.show(&id)["labels"], b.show(&id)["labels"]);
}

#[test]
fn online_set_state_reloads_post_sync_state_and_reports_concurrent_peer_drift() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let id = a.create_with(
        "Race target",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    sync_in_order(&[&a, &b]);

    b.bead(["set-state", &id, "waiting=vendor"]);
    let reply = a.expect_json(["set-state", &id, "waiting=client"]);
    assert_eq!(
        reply["labels"],
        json!(["waiting:client", "waiting:vendor"]),
        "online set-state must return the post-sync merged labels: {reply:?}"
    );
    assert_eq!(
        reply["conflict_values"],
        json!(["waiting:client", "waiting:vendor"]),
        "{reply:?}"
    );
    assert_eq!(reply["diverged"].as_bool(), Some(true), "{reply:?}");
}

#[test]
fn online_set_state_clear_and_comment_reassert_report_concurrent_peer_divergence() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    let clear_id = a.create_with(
        "Clear race",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    let switch_id = a.create_with(
        "Comment switch race",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    let dropped_id = a.create_with(
        "Comment clear race",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    sync_in_order(&[&a, &b]);

    b.bead(["set-state", &clear_id, "waiting=vendor"]);
    let clear_human = a.run(["set-state", &clear_id, "waiting="]);
    clear_human.assert_ok();
    assert!(
        clear_human
            .stdout
            .contains("still has a value after sync (waiting:vendor)"),
        "{}",
        clear_human.stdout
    );
    assert_eq!(a.show(&clear_id)["labels"], json!(["waiting:vendor"]));

    b.bead(["set-state", &switch_id, "waiting=vendor"]);
    let switch_json = a.expect_json([
        "set-state",
        &switch_id,
        "waiting=owner",
        "-r",
        "still waiting",
    ]);
    assert_eq!(switch_json["labels"], json!(["waiting:vendor"]));
    assert_eq!(switch_json["conflict_values"], json!(["waiting:vendor"]));
    assert_eq!(switch_json["diverged"].as_bool(), Some(true));

    b.bead(["set-state", &dropped_id, "waiting="]);
    let dropped_human = a.run([
        "set-state",
        &dropped_id,
        "waiting=owner",
        "-r",
        "still waiting",
    ]);
    dropped_human.assert_ok();
    assert!(
        !dropped_human.stdout.contains("already set")
            && dropped_human
                .stdout
                .contains("was cleared concurrently during sync"),
        "{}",
        dropped_human.stdout
    );

    let multi_comment_id = a.create_with(
        "Comment multi race",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    let multi_clear_id = a.create_with(
        "Clear multi race",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    sync_in_order(&[&a, &b]);

    b.bead(["update", &multi_comment_id, "--add-label", "waiting:vendor"]);
    let multi_comment_human = a.run([
        "set-state",
        &multi_comment_id,
        "waiting=owner",
        "-r",
        "still waiting",
    ]);
    multi_comment_human.assert_ok();
    assert!(
        !multi_comment_human.stdout.contains("already set")
            && multi_comment_human
                .stdout
                .contains("has concurrent values after sync"),
        "{}",
        multi_comment_human.stdout
    );

    b.bead([
        "update",
        &multi_clear_id,
        "--add-label",
        "waiting:client,waiting:vendor",
    ]);
    let multi_clear_human = a.run(["set-state", &multi_clear_id, "waiting="]);
    multi_clear_human.assert_ok();
    assert!(
        multi_clear_human
            .stdout
            .contains("still has values after sync (waiting:client, waiting:vendor)")
            && multi_clear_human
                .stdout
                .contains(&format!("bead set-state {multi_clear_id} waiting=")),
        "{}",
        multi_clear_human.stdout
    );
}

#[test]
fn interrupted_set_state_append_never_clears_dimension() {
    let (_sandbox, a) = crate::this_build_tracker("set-state-torn");
    let id = a.create_with(
        "Torn write target",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    write_config(&a, &json!({ "ready_exclude_labels": ["waiting:*"] }));

    let killed = a
        .cmd([
            "set-state",
            &id,
            "waiting=client",
            "-r",
            "awaiting client sign-off",
            "--offline",
        ])
        .env("BEAD_FAILPOINTS", "append.mid=torn-sigkill")
        .run();
    assert_eq!(killed.returncode(), -9, "{}", killed.stderr);

    let labels = a.show(&id)["labels"]
        .as_array()
        .expect("labels")
        .iter()
        .filter_map(Json::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(
        labels.iter().any(|label| label.starts_with("waiting:")),
        "torn append must never silently clear the waiting dimension: {labels:?}"
    );
    assert_eq!(a.run_json(["ready"]).assert_json(), json!([]));

    a.bead(["set-state", &id, "waiting=client"]);
    assert_eq!(a.show(&id)["labels"], json!(["waiting:client"]));
}

#[test]
fn lint_exclusive_dimensions_scopes_multi_value_checks_and_ignores_urls() {
    let (_sandbox, a) = local_tracker("lint-scope");
    let id = a.create_with(
        "Multi-tag issue",
        &[
            "--acceptance",
            "done",
            "-l",
            "area:cli,area:core,waiting:owner,waiting:client,https://a.invalid,https://b.invalid",
        ],
    );

    let unscoped = a.expect_json(["lint"]);
    let dims: Vec<&str> = unscoped["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .filter_map(|f| f["dimension"].as_str())
        .collect();
    assert_eq!(
        dims,
        ["area", "waiting"],
        "URLs must be ignored: {unscoped:?}"
    );

    write_config(&a, &json!({ "exclusive_dimensions": ["waiting"] }));
    let scoped = a.expect_json(["lint"]);
    assert_eq!(scoped["count"].as_i64(), Some(1), "{scoped:?}");
    assert_eq!(scoped["findings"][0]["id"].as_str(), Some(id.as_str()));
    assert_eq!(scoped["findings"][0]["dimension"].as_str(), Some("waiting"));

    write_config(&a, &json!({ "exclusive_dimensions": [] }));
    let disabled = a.expect_json(["lint"]);
    assert_eq!(disabled["count"].as_i64(), Some(0), "{disabled:?}");
}

#[test]
fn lint_reports_closed_issue_dimensions_when_configured_and_clears_after_set_state() {
    let (_sandbox, a) = local_tracker("lint-closed");
    let open_missing = a.create("Needs acceptance");
    let closed_waiting = a.create_with(
        "Closed with waiting label",
        &["--acceptance", "done", "-l", "waiting:owner,area:cli"],
    );
    a.bead(["close", &closed_waiting, "-r", "done"]);
    let deleted_waiting = a.create_with(
        "Deleted with waiting label",
        &["--acceptance", "done", "-l", "waiting:owner"],
    );
    a.bead(["delete", &deleted_waiting, "-r", "duplicate"]);

    let before_config = a.expect_json(["lint"]);
    assert_eq!(before_config["count"].as_i64(), Some(1));
    assert_eq!(
        before_config["findings"][0]["id"].as_str(),
        Some(open_missing.as_str())
    );

    write_config(&a, &json!({ "lint_closed_dimensions": ["waiting"] }));

    let with_config = a.expect_json(["lint"]);
    assert_eq!(with_config["count"].as_i64(), Some(2), "{with_config:?}");
    let findings = with_config["findings"].as_array().expect("findings");
    let closed_finding = findings
        .iter()
        .find(|f| f["id"].as_str() == Some(closed_waiting.as_str()))
        .expect("closed waiting finding");
    assert_eq!(closed_finding["kind"].as_str(), Some("closed_dimension"));
    assert_eq!(closed_finding["dimension"].as_str(), Some("waiting"));
    assert_eq!(closed_finding["labels"], json!(["waiting:owner"]));
    assert!(
        closed_finding["problem"]
            .as_str()
            .is_some_and(|p| p.contains("closed issue still has dimension 'waiting' label")),
        "{closed_finding:?}"
    );
    assert!(
        !findings
            .iter()
            .any(|f| f["id"].as_str() == Some(deleted_waiting.as_str())),
        "tombstoned issues must not be flagged as closed-dimension lint findings: {findings:?}"
    );

    let human = a.run(["lint"]);
    human.assert_ok();
    assert!(
        human.stdout.contains(&format!(
            "{closed_waiting}: closed issue still has dimension 'waiting'"
        )),
        "{}",
        human.stdout
    );

    a.bead(["set-state", &closed_waiting, "waiting="]);
    let after_clear = a.expect_json(["lint"]);
    assert_eq!(after_clear["count"].as_i64(), Some(1), "{after_clear:?}");
    assert_eq!(
        after_clear["findings"][0]["id"].as_str(),
        Some(open_missing.as_str())
    );
}

#[test]
fn set_state_supports_by_uid_offline_and_validates_inputs() {
    let (_sandbox, a) = crate::tracker("set-state-validate");
    let created = a.expect_json(["create", "Target", "--acceptance", "ok"]);
    let id = created["id"].as_str().expect("id").to_owned();
    let uid = created["uid"].as_str().expect("uid").to_owned();

    let offline = a.expect_json(["set-state", "--by-uid", &uid, "stage=review", "--offline"]);
    assert_eq!(offline["id"].as_str(), Some(id.as_str()));
    assert_eq!(offline["labels"], json!(["stage:review"]));
    assert_eq!(offline["unpublished"].as_i64(), Some(1));

    for bad in [
        &["set-state", &id, "no-equals"][..],
        &["set-state", &id, "=value"],
        &["set-state", &id, "bad:dim=val"],
        &["set-state", &id, "stage=bad value"],
        &["set-state", &id, "stage=bad*"],
        &["set-state", &id, "stage=//vendor"],
        &["set-state", &id, "stage=ok", "-r", "   "],
    ] {
        let (human, json) = validation_errors(&a, bad);
        assert!(human.stderr.starts_with("Error: "), "{bad:?}: {human:?}");
        assert!(json.stderr.contains("VALIDATION"), "{bad:?}: {json:?}");
    }

    let missing = a.run_json(["set-state", "ex-missing", "stage=review"]);
    missing.assert_exit(1).assert_error_code("ISSUE_NOT_FOUND");
}
