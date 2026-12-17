use beadroll_test_support::{Json, Machine, Sandbox, git, json, json_find, json_ids, path_text};

use super::fixtures::{commit_at, empty_commit, record};

fn with_keys(keys: &[&str]) -> (Sandbox, Machine) {
    let (sandbox, machine) = crate::rust_only_tracker("audit");
    let records: Vec<_> = keys.iter().map(|key| record(key, key, json!({}))).collect();
    let path = sandbox.records("issues.jsonl", &records);
    machine.bead(["import", path_text(&path)]);
    (sandbox, machine)
}

#[test]
fn merge_references_find_a_default_branch_claim_without_reading_texts_or_writing() {
    let (sandbox, a) = crate::rust_only_tracker("audit");
    let held = a.create_with("Held on main", &["-d", "Only the outline is needed"]);
    a.bead(["claim", &held]);
    let open = a.create("Still open");
    let side = a.create("Only mentioned on the side");
    let closed = a.create_with("Finished", &["-s", "closed"]);
    let gone = a.create("Gone");
    a.bead(["delete", &gone]);
    let deferred = a.create_with("Later", &["-s", "deferred"]);
    let before = a.expect_json(["snapshot"])["frontier"].clone();
    let tip = sandbox.journal_tip();

    a.git(&["checkout", "-q", "-b", "topic"]);
    empty_commit(a.checkout(), &format!("Work for {side}"));
    a.git(&["checkout", "-q", "main"]);
    let subject = format!("Merge branch 'topic' for {open}");
    let body = format!("Addresses ({held}).\n\nAlso {closed}, {gone}, {deferred} and {open}.");
    a.git(&[
        "merge", "-q", "--no-ff", "-m", &subject, "-m", &body, "topic",
    ]);
    let sha = a.git(&["rev-parse", "HEAD"]);
    a.git(&["checkout", "-q", "topic"]);

    a.list(&[]);
    let texts = a.store().join("projection-texts");
    std::fs::remove_file(&texts).unwrap();
    let doc = a
        .cmd(["landed"])
        .failpoints("projection.read-index=exit(97)")
        .expect_json();
    assert!(!texts.exists());
    assert_eq!(doc["default_branch"].as_str(), Some("main"));
    assert_eq!(doc["history_incomplete"], Json::Bool(false));
    assert_eq!(doc["count"].as_i64(), Some(2));
    let mut keys = [open.as_str(), held.as_str()];
    keys.sort();
    assert_eq!(json_ids(&doc["issues"]), keys);
    let issue = json_find(&doc["issues"], "id", &held);
    assert_eq!(issue["status"].as_str(), Some("in_progress"));
    assert_eq!(issue["title"].as_str(), Some("Held on main"));
    assert!(issue["uid"].as_str().is_some());
    assert_eq!(issue["commit"].as_str(), Some(sha.as_str()));
    assert_eq!(issue["subject"].as_str(), Some(subject.as_str()));
    assert_eq!(issue["match_kind"].as_str(), Some("full_key"));
    assert_eq!(a.expect_json(["landed"]), doc);

    let human = a.run(["landed"]);
    human.assert_ok();
    assert!(human.stdout.contains("referenced by a merged commit"));
    assert!(
        human
            .stdout
            .contains("Verify each issue's acceptance criteria")
    );
    assert!(human.stdout.contains(&sha) && human.stdout.contains(&subject));
    assert!(human.stdout.contains("full_key") && human.stdout.contains("Held on main"));
    assert_eq!(sandbox.journal_tip(), tip);
    assert_eq!(a.expect_json(["snapshot"])["frontier"], before);
}

#[test]
fn dotted_children_and_longer_words_never_identify_a_parent() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "ex-ab12.1", "ex-ab12.10", "ex-ab12.1.2"]);
    empty_commit(
        a.checkout(),
        "xex-ab12 ex-ab123 ex-ab12_extra ex-ab12.17 ex-ab12.1.23",
    );
    assert_eq!(a.expect_json(["landed"])["count"].as_i64(), Some(0));
    empty_commit(
        a.checkout(),
        "Fix [ex-ab12.1.2]\n\nSee ex-ab12.10, ex-ab12.1.",
    );
    assert_eq!(
        json_ids(&a.expect_json(["landed"])["issues"]),
        ["ex-ab12.1", "ex-ab12.1.2", "ex-ab12.10"]
    );
}

#[test]
fn short_keys_only_match_the_source_branch_in_opted_in_merge_subjects() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "ex-cd34", "ex-xy", "ex-ef56", "ex-gh78"]);
    for msg in [
        "Merge pull request #42 from org/feat/ab12-fix",
        "Merge branch 'topic/cd34-test' into main",
        "Merge branch 'topic/xy-short'",
        "Merge branch 'topic/ef567-extra'",
        "Merge pull request #7 from org/feat/other-ef56",
        "Mention ef56-fix\n\nMerge branch 'feat/ef56-fix'",
        "Merge branch 'gh78-test'\n\nFixes ex-gh78",
    ] {
        empty_commit(a.checkout(), msg);
    }
    assert_eq!(json_ids(&a.expect_json(["landed"])["issues"]), ["ex-gh78"]);
    let doc = a.expect_json(["landed", "--match-short"]);
    let rows = &doc["issues"];
    assert_eq!(json_ids(rows), ["ex-gh78", "ex-cd34", "ex-ab12"]);
    assert_eq!(rows[0]["match_kind"].as_str(), Some("full_key"));
    for i in [1, 2] {
        assert_eq!(rows[i]["match_kind"].as_str(), Some("branch_name"));
    }
}

#[test]
fn newest_reference_wins_with_an_inclusive_date_and_an_issue_limit() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "ex-cd34", "ex-ef56"]);
    commit_at(
        a.checkout(),
        "Earlier ex-ab12 ex-ef56",
        Some("2025-03-01T23:59:59Z"),
    );
    commit_at(
        a.checkout(),
        "Latest ex-cd34 ex-ab12",
        Some("2025-03-02T01:00:00+01:00"),
    );
    let doc = a.expect_json(["landed", "--since", "2025-03-02"]);
    assert_eq!(json_ids(&doc["issues"]), ["ex-ab12", "ex-cd34"]);
    assert_eq!(
        doc["issues"][0]["commit_date"].as_str(),
        Some("2025-03-02T00:00:00Z")
    );
    assert_eq!(
        doc["issues"][0]["subject"].as_str(),
        Some("Latest ex-cd34 ex-ab12")
    );
    let after = a.expect_json(["landed", "--since", "2025-03-02T00:00:00.001Z"]);
    assert_eq!(after["count"].as_i64(), Some(0));
    let one = a.expect_json(["landed", "--limit", "1"]);
    assert_eq!(json_ids(&one["issues"]), ["ex-ab12"]);
    assert_eq!(one["count"].as_i64(), Some(1));
    let all = a.expect_json(["landed", "--limit", "0"]);
    assert_eq!(json_ids(&all["issues"]), ["ex-ab12", "ex-cd34", "ex-ef56"]);
    let human = a.run(["landed", "--limit", "1"]);
    human.assert_ok();
    assert!(human.stdout.contains("2 issues not shown"));
    assert!(!human.stdout.contains("ex-ef56"));
}

#[test]
fn schema_and_validation_offer_no_write_mode() {
    let (_sandbox, a) = crate::rust_only_tracker("audit");
    let schema = a.expect_json(["schema", "landed"]);
    let args = &schema["commands"][0]["args"];
    assert_eq!(args.as_array().unwrap().len(), 3);
    assert_eq!(
        json_find(args, "name", "since")["type"].as_str(),
        Some("string")
    );
    assert_eq!(
        json_find(args, "name", "limit")["minimum"].as_i64(),
        Some(0)
    );
    assert_eq!(
        json_find(args, "name", "match_short")["default"],
        Json::Bool(false)
    );
    a.run_json(["landed", "--fix"])
        .assert_exit(2)
        .assert_error_code("USAGE");
    a.run_json(["landed", "--limit", "-1"])
        .assert_error_code("VALIDATION");
    a.run_json(["landed", "--since", "2025-02-29"])
        .assert_error_code("VALIDATION");
}

#[test]
fn missing_default_branch_does_not_fall_back_to_the_current_branch() {
    let (_sandbox, a) = super::fixtures::local_tracker("topic");
    let key = a.create("Mentioned on a feature branch");
    a.git(&["branch", "-m", "topic"]);
    empty_commit(a.checkout(), &key);
    let doc = a.expect_json(["landed"]);
    assert!(doc.get("default_branch").is_none());
    assert_eq!(doc["history_incomplete"], Json::Bool(true));
    assert_eq!(doc["issues"], json!([]));
    let human = a.run(["landed"]);
    human.assert_ok();
    assert!(human.stdout.contains("No default branch history"));
}

#[test]
fn shallow_history_reports_only_locally_available_messages() {
    let (sandbox, a) = with_keys(&["ex-ab12", "ex-cd34"]);
    empty_commit(a.checkout(), "Old ex-ab12");
    empty_commit(a.checkout(), "New ex-cd34");
    let shallow = sandbox.root().join("shallow");
    let source = format!("file://{}", path_text(a.checkout()));
    git(
        [
            "clone",
            "-q",
            "--depth=1",
            "--branch=main",
            &source,
            path_text(&shallow),
        ],
        None,
    );
    let workspace = a.store().file_name().unwrap().to_owned();
    let doc = a
        .cmd(["landed"])
        .cwd(&shallow)
        .env("BEAD_WORKSPACE", workspace)
        .expect_json();
    assert_eq!(doc["history_incomplete"], Json::Bool(true));
    assert_eq!(doc["commits_scanned"].as_i64(), Some(1));
    assert_eq!(json_ids(&doc["issues"]), ["ex-cd34"]);
}

#[test]
fn a_missing_parent_in_a_promisor_repository_never_triggers_a_fetch() {
    let (sandbox, a) = with_keys(&["ex-ab12"]);
    empty_commit(a.checkout(), "Absent parent");
    let parent = a.git(&["rev-parse", "HEAD"]);
    empty_commit(a.checkout(), "Reference ex-ab12");
    let object = a
        .checkout()
        .join(".git/objects")
        .join(&parent[..2])
        .join(&parent[2..]);
    std::fs::remove_file(&object).unwrap();
    let trace = sandbox.root().join("landed-trace");
    let doc = a
        .cmd(["landed"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .env("GIT_NO_LAZY_FETCH", "0")
        .env("GIT_TRACE", &trace)
        .expect_json();
    assert_eq!(doc["history_incomplete"], Json::Bool(true));
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains("--missing=print"), "{trace}");
    for command in ["git fetch", "git push", "git ls-remote", "git-upload-pack"] {
        assert!(!trace.contains(command), "{trace}");
    }
    assert!(!object.exists());
}
