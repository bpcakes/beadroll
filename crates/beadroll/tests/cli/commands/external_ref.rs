use std::time::Duration;

use beadroll_test_support::{ProcessGroup, json, json_id};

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
    assert_eq!(existing["uid"], made["uid"]);
    assert_eq!(existing["title"], made["title"]);
    assert_eq!(existing["description"], made["description"]);
    assert_eq!(existing["comments"][0]["text"].as_str(), Some("pending"));
    let human = a.run(args);
    assert!(
        human
            .assert_ok()
            .stdout
            .contains(&format!("existing issue {id}"))
    );
    let silent = args.into_iter().chain(["--silent"]);
    assert_eq!(a.run(silent.clone()).assert_ok().stdout, format!("{id}\n"));
    assert_eq!(a.expect_json(silent), json!({"id": id, "existing": true}));
    let after = a.info();
    for field in ["events", "frontier", "unpublished"] {
        assert_eq!(before[field], after[field]);
    }
    assert_eq!(sandbox.journal_tip(), tip);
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
    ] {
        a.run_json(args).assert_exit(2).assert_error_code("USAGE");
    }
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
    let mut ids = [a.create_with("one", &opts), b.create_with("two", &opts)];
    exchange(&a, &b);
    ids.sort();
    let [first, second] = ids;
    assert_ne!(first, second);
    let lint = a.expect_json(["lint"]);
    assert_eq!(lint, b.expect_json(["lint"]));
    assert_eq!(lint["count"].as_i64(), Some(1));
    let finding = &lint["findings"][0];
    assert_eq!(finding["kind"].as_str(), Some("duplicate_external_ref"));
    assert_eq!(finding["external_ref"].as_str(), Some("run/42"));
    assert_eq!(json_id(finding), second);
    assert_eq!(finding["duplicate_of"].as_str(), Some(first.as_str()));
    let human = a.run(["lint"]);
    for part in [&first[..], &second, "duplicate external_ref", "run/42"] {
        assert!(human.assert_ok().stdout.contains(part));
    }
    for machine in [&a, &b] {
        assert_eq!(machine.create_with("retry", &opts), first);
    }
    a.bead(["close", &first]);
    assert_eq!(a.create_with("retry", &opts), second);
    let extra = a.create_with("extra", &["--external-ref", "run/42", "-t", "chore"]);
    a.bead(["delete", &extra]);
    for title in ["empty", "another empty"] {
        a.create_with(title, &["--external-ref", "", "-t", "chore"]);
    }
    assert_eq!(a.expect_json(["lint"])["count"].as_i64(), Some(0));
}
