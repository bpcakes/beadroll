use std::time::Duration;

use beadroll_test_support::{Gate, ProcessGroup, json, json_id};

use super::fixtures::local_tracker;
use crate::fixtures::exchange;

#[test]
fn existing_reference_returns_the_original_detail_without_writing_or_publishing() {
    let (sandbox, a) = crate::tracker("filer");
    let parent = a.create("parent");
    let made = a.expect_json([
        "create",
        "First",
        "--external-ref",
        "ci:lint",
        "--if-absent",
        "--description",
        "original body",
        "--parent",
        &parent,
    ]);
    let id = json_id(&made);
    assert!(made.get("existing").is_none());
    a.bead(["comments", "add", &id, "pending", "--offline"]);
    let before = a.info();
    let tip = sandbox.journal_tip();
    let args = [
        "create",
        "Again",
        "--if-absent",
        "--external-ref",
        "ci:lint",
        "--parent",
        &parent,
        "--deps",
        &parent,
        "--labels",
        "changed",
    ];
    let existing = a.expect_json(args);
    assert_eq!(existing["existing"], json!(true));
    assert_eq!(existing["unpublished"], json!(1));
    assert_eq!(existing["uid"], made["uid"]);
    assert_eq!(existing["title"], made["title"]);
    assert_eq!(existing["description"], made["description"]);
    assert_eq!(existing["comments"][0]["text"].as_str(), Some("pending"));
    let human = a.run(args);
    let human_out = human.assert_ok();
    assert!(human_out.stdout.contains(&format!("existing issue {id}")));
    assert!(human_out.stdout.contains("not yet published"));
    let silent = args.into_iter().chain(["--silent"]);
    let silent_human = a.run(silent.clone());
    let silent_out = silent_human.assert_ok();
    assert_eq!(silent_out.stdout, format!("{id}\n"));
    assert!(silent_out.stderr.contains("not yet published"));
    assert_eq!(
        a.expect_json(silent.clone()),
        json!({"id": (id.as_str()), "existing": true, "unpublished": 1})
    );
    let after = a.info();
    for field in ["events", "frontier", "unpublished"] {
        assert_eq!(before[field], after[field]);
    }
    assert_eq!(sandbox.journal_tip(), tip);
    a.sync();
    let synced = a.expect_json(args);
    assert_eq!(synced["existing"], json!(true));
    assert!(synced.get("unpublished").is_none());
    assert_eq!(
        a.expect_json(silent),
        json!({"id": (id.as_str()), "existing": true})
    );
}

#[test]
fn reference_matches_all_live_states_and_can_be_reused_after_close_or_delete() {
    let (_sandbox, a) = local_tracker("states");
    let options = ["--if-absent", "--external-ref", "ref"];
    let id = a.create_with("open", &options);
    for status in ["blocked", "deferred", "open"] {
        a.bead(["update", &id, "--status", status]);
        assert_eq!(a.create_with("repeat", &options), id);
    }
    a.bead(["claim", &id, "--offline"]);
    assert_eq!(a.create_with("claimed", &options), id);
    a.bead(["close", &id]);
    let next = a.create_with("next", &options);
    assert_ne!(next, id);
    a.bead(["delete", &next]);
    let last = a.create_with("last", &options);
    assert_ne!(last, next);
    assert_ne!(last, id);
    assert_ne!(
        last,
        a.create_with("case", &["--external-ref", "REF", "--if-absent"])
    );
    for args in [
        vec!["create", "bad", "--if-absent"],
        vec!["create", "bad", "--if-absent", "--external-ref", ""],
        vec!["create", "bad", "--if-absent", "--external-ref", "   "],
    ] {
        a.run_json(args).assert_exit(2).assert_error_code("USAGE");
    }
    a.run_json([
        "create",
        "already-done",
        "--if-absent",
        "--external-ref",
        "done-ref",
        "--status",
        "closed",
    ])
    .assert_exit(1)
    .assert_error_code("VALIDATION");
}

#[test]
fn concurrent_local_filers_share_one_creation() {
    let (_sandbox, a) = local_tracker("concurrent");
    let mut children: Vec<_> = (0..4)
        .map(|_| {
            a.cmd([
                "create",
                "build",
                "--external-ref",
                "ci",
                "--if-absent",
                "--json",
            ])
            .spawn(ProcessGroup::Own)
        })
        .collect();
    let replies: Vec<_> = children
        .iter_mut()
        .map(|child| child.communicate(Duration::from_secs(15)).assert_json())
        .collect();
    assert!(replies.iter().all(|row| row["uid"] == replies[0]["uid"]));
    assert_eq!(
        replies
            .iter()
            .filter(|row| row.get("existing").is_none())
            .count(),
        1
    );
}

#[test]
fn offline_duplicate_references_converge_on_a_deterministic_choice_and_lint_finding() {
    let (_sandbox, a, b) = crate::tracker_with_new_peer();
    b.sync();
    let opts = [
        "--external-ref",
        "run/42",
        "--if-absent",
        "--offline",
        "-t",
        "chore",
    ];
    let mut ids = [
        a.create_with("one", &opts),
        b.create_with("two", &opts),
        a.create_with("three", &["--external-ref", "run/42", "-t", "chore"]),
    ];
    exchange(&a, &b);
    ids.sort();
    let [first, second, third] = ids;
    assert_ne!(first, second);
    assert_ne!(second, third);
    let lint = a.expect_json(["lint"]);
    assert_eq!(lint, b.expect_json(["lint"]));
    assert_eq!(lint["count"].as_i64(), Some(2));
    for (index, expected_id) in [(0, &second), (1, &third)] {
        let finding = &lint["findings"][index];
        assert_eq!(finding["kind"].as_str(), Some("duplicate_external_ref"));
        assert_eq!(finding["external_ref"].as_str(), Some("run/42"));
        assert_eq!(json_id(finding), *expected_id);
        assert_eq!(finding["duplicate_of"].as_str(), Some(first.as_str()));
        assert_eq!(
            finding["problem"].as_str(),
            Some(format!("duplicate external_ref 'run/42', also used by {first}").as_str())
        );
    }
    let human = a.run(["lint"]);
    for part in [
        &first[..],
        &second,
        &third,
        "duplicate external_ref",
        "'run/42'",
    ] {
        assert!(human.assert_ok().stdout.contains(part));
    }
    for machine in [&a, &b] {
        assert_eq!(machine.create_with("retry", &opts), first);
    }
    a.bead(["close", &first]);
    a.bead(["close", &third]);
    assert_eq!(a.create_with("retry", &opts), second);
    let extra = a.create_with("extra", &["--external-ref", "run/42", "-t", "chore"]);
    a.bead(["delete", &extra]);
    for (title, value) in [
        ("empty", ""),
        ("another empty", ""),
        ("blank", "   "),
        ("another blank", "\t "),
    ] {
        a.create_with(title, &["--external-ref", value, "-t", "chore"]);
    }
    assert_eq!(a.expect_json(["lint"])["count"].as_i64(), Some(0));
}

#[test]
fn conditional_create_and_lint_fail_when_an_accepted_attempt_cannot_be_read() {
    let (_sandbox, a) = crate::this_build_tracker("strict");
    let id = a.create_with("held", &["-t", "chore"]);
    a.bead(["update", &id, "--claim", "--external-ref", "attempt:key"]);
    let before = a.info()["events"].clone();
    let projection = a.store().join("projection");
    for args in [
        vec![
            "create",
            "duplicate",
            "--external-ref",
            "attempt:key",
            "--if-absent",
            "--offline",
        ],
        vec!["lint"],
    ] {
        if projection.exists() {
            std::fs::remove_file(&projection).unwrap();
        }
        a.cmd(args)
            .failpoints("journal.read-attempt@always=errno(EIO)")
            .run_json()
            .assert_exit(1)
            .assert_error_code("IO");
    }
    assert_eq!(a.info()["events"], before);
}

#[test]
fn existing_reference_json_includes_unconfirmed_claim_history_and_reopen_reason() {
    let (_sandbox, a) = crate::this_build_tracker("unconfirmed-hit");
    let id = a.create_with("held", &["--external-ref", "ci:pending", "--if-absent"]);
    a.bead(["claim", &id]);
    a.bead(["close", &id, "-r", "first pass"]);
    a.bead(["reopen", &id, "-r", "still failing"]);
    a.cmd(["claim", &id])
        .failpoints("ownership.before-publish=exit(98)")
        .run()
        .assert_exit(98);
    let shown = a.show(&id);
    assert_eq!(shown["unconfirmed"].as_array().map(<[_]>::len), Some(1));
    assert_eq!(shown["claim_history"].as_array().map(<[_]>::len), Some(1));
    assert_eq!(
        shown["reopen_reason"]["reason"].as_str(),
        Some("still failing")
    );
    let hit = a.expect_json([
        "create",
        "again",
        "--external-ref",
        "ci:pending",
        "--if-absent",
    ]);
    assert_eq!(hit["existing"], json!(true));
    assert_eq!(hit["unconfirmed"], shown["unconfirmed"]);
    assert_eq!(hit["claim_history"], shown["claim_history"]);
    assert_eq!(hit["reopen_reason"], shown["reopen_reason"]);
}

#[test]
fn existing_reference_retries_if_matched_issue_closes_before_json_hydration() {
    let (sandbox, a) = crate::this_build_tracker("hydration-race");
    let first = a.create_with("first", &["--external-ref", "ci:race", "--if-absent"]);
    let gate = Gate::new(&sandbox, "before-hydrate");
    let (run, _) = gate.run_paused(
        a.cmd([
            "create",
            "second",
            "--external-ref",
            "ci:race",
            "--if-absent",
            "--json",
        ])
        .failpoints(&format!("projection.read@nth(2)={}", gate.action())),
        || a.bead(["close", &first]),
    );
    let created = run.assert_json();
    assert!(created.get("existing").is_none(), "{created:?}");
    assert_eq!(created["status"].as_str(), Some("open"));
    assert_ne!(json_id(&created), first);
}
