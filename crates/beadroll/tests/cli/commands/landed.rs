mod edge_cases;

use std::path::{Path, PathBuf};

use beadroll_test_support::{
    Invocation, Json, Machine, Sandbox, converge, git, json, json_find, json_ids, loose_object,
    path_text,
};

use super::fixtures::{commit_at, empty_commit, record};

pub(super) fn with_keys(keys: &[&str]) -> (Sandbox, Machine) {
    let (sandbox, machine) = crate::this_build_tracker("audit");
    let records: Vec<_> = keys.iter().map(|key| record(key, key, json!({}))).collect();
    let path = sandbox.records("issues.jsonl", &records);
    machine.bead(["import", path_text(&path)]);
    (sandbox, machine)
}

#[test]
fn merge_references_find_a_default_branch_claim_without_reading_texts_or_writing() {
    let (sandbox, a) = crate::this_build_tracker("audit");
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
    assert_eq!(doc["history_truncated"], Json::Bool(false));
    assert_eq!(doc["count"].as_i64(), Some(2));
    assert_eq!(doc["total"].as_i64(), Some(2));
    assert_eq!(doc["has_more"], Json::Bool(false));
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

    assert_human_landed_report(&a, &sha, &subject);
    assert_eq!(sandbox.journal_tip(), tip);
    assert_eq!(a.expect_json(["snapshot"])["frontier"], before);
}

fn assert_human_landed_report(a: &Machine, sha: &str, subject: &str) {
    let human = a.run(["landed"]);
    human.assert_ok();
    for needle in [
        "referenced by a merged commit",
        "Verify each issue's acceptance criteria",
        sha,
        subject,
        "full_key",
        "Held on main",
    ] {
        assert!(human.stdout.contains(needle), "{needle}: {}", human.stdout);
    }
}

#[test]
fn dotted_children_and_longer_words_never_identify_a_parent() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "ex-ab12.1", "ex-ab12.10", "ex-ab12.1.2"]);
    empty_commit(
        a.checkout(),
        "xex-ab12 other-ex-ab12 --ex-ab12 ex-ab123 ex-ab12_extra ex-ab12.17 ex-ab12.1.23",
    );
    assert_eq!(a.expect_json(["landed"])["count"].as_i64(), Some(0));
    empty_commit(
        a.checkout(),
        "Fix [ex-ab12.1.2]\n\nSee ex-ab12.10..ex-ab12.1...done",
    );
    assert_eq!(
        json_ids(&a.expect_json(["landed"])["issues"]),
        ["ex-ab12.1", "ex-ab12.1.2", "ex-ab12.10"]
    );
}

#[test]
fn imported_prefixes_hyphenated_keys_and_case_variants_resolve_longest_match() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "mixed");
    a.bead(["init", "--prefix", "own"]);
    let records = vec![
        record("bd-ab12", "Imported prefix", json!({})),
        record("own-ab12", "Tracker prefix", json!({})),
        record("br-account", "Shorter prefix key", json!({})),
        record(
            "br-account-research-fap",
            "Longer closed key",
            json!({"status": "closed"}),
        ),
        record("br-account-research-fap.1", "Hyphenated child", json!({})),
    ];
    let path = sandbox.records("mixed.jsonl", &records);
    a.bead(["import", path_text(&path)]);
    empty_commit(
        a.checkout(),
        "other-own-ab12 --own-ab12 Fix br-account-research-fap",
    );
    assert_eq!(a.expect_json(["landed"])["count"].as_i64(), Some(0));
    empty_commit(
        a.checkout(),
        "BD-AB12..Own-ab12 and br-account-research-fap.1...done",
    );
    assert_eq!(
        json_ids(&a.expect_json(["landed"])["issues"]),
        ["bd-ab12", "br-account-research-fap.1", "own-ab12"]
    );
}

#[test]
fn short_keys_only_match_the_source_branch_in_opted_in_merge_subjects() {
    let (_sandbox, a) = with_keys(&[
        "ex-ab12", "ex-cd34", "ex-xy", "ex-ef56", "ex-gh78", "ex-1234",
    ]);
    for msg in [
        "Merge pull request #42 from org/feat/ab12-fix  ",
        "Merge remote-tracking branch 'origin/topic/CD34-test' into main",
        "Merge branch 'topic/xy-short'",
        "Merge branch 'topic/ef567-extra'",
        "Merge pull request #7 from org/feat/other-ef56",
        "Merge pull request #9 from org/1234-github-issue",
        "Merge branch 'ef56-task' into main extra",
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
fn short_matching_does_not_reinterpret_a_full_key_branch_as_another_issue() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "team-prefix");
    a.bead(["init", "--prefix", "team"]);
    let records = vec![
        record("team-ab12", "Real target", json!({})),
        record("team-team", "Prefix-named issue", json!({})),
    ];
    let path = sandbox.records("team.jsonl", &records);
    a.bead(["import", path_text(&path)]);
    empty_commit(a.checkout(), "Merge branch 'fix/team-ab12-retry'");
    let doc = a.expect_json(["landed", "--match-short"]);
    assert_eq!(json_ids(&doc["issues"]), ["team-ab12"]);
    assert_eq!(doc["issues"][0]["match_kind"].as_str(), Some("full_key"));
}

fn colliding_children(sandbox: &Sandbox) -> (Machine, Machine, String, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex", "--offline"]);
    let parent = a.create_with("Parent", &["--offline"]);
    a.sync();
    let b = Machine::new(sandbox, "b").synced();
    let child_a = a.create_with("Child A", &["--parent", &parent, "--offline"]);
    let child_b = b.create_with("Child B", &["--parent", &parent, "--offline"]);
    assert_eq!(child_a, child_b);
    (a, b, parent, child_a)
}

#[test]
fn renumbered_keys_are_flagged_as_ambiguous_across_competing_issues() {
    let sandbox = crate::sandbox();
    let (a, b, parent, child_key) = colliding_children(&sandbox);
    converge(&[&a, &b]);

    empty_commit(a.checkout(), &format!("Fix {child_key}"));
    let doc = a.expect_json(["landed"]);
    assert_eq!(doc["count"].as_i64(), Some(2));
    assert_eq!(
        json_ids(&doc["issues"]),
        [format!("{parent}.1"), format!("{parent}.2")]
    );
    for row in doc["issues"].as_array().unwrap() {
        assert_eq!(row["matched_key"].as_str(), Some(child_key.as_str()));
        assert_eq!(row["ambiguous"], Json::Bool(true));
    }
    let human = a.run(["landed"]);
    human.assert_ok();
    assert!(human.stdout.contains("was renumbered during sync"));
}

#[test]
fn newest_reference_wins_with_an_inclusive_date_and_an_issue_limit() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "ex-cd34", "ex-ef56"]);
    commit_at(
        a.checkout(),
        "Earlier ex-ab12 ex-ef56",
        Some("2099-03-01T23:59:59Z"),
    );
    commit_at(
        a.checkout(),
        "Latest ex-cd34 ex-ab12",
        Some("2099-03-02T01:00:00+01:00"),
    );
    let doc = a.expect_json(["landed", "--since", "2099-03-02"]);
    assert_eq!(doc["commits_scanned"].as_i64(), Some(1));
    assert_eq!(json_ids(&doc["issues"]), ["ex-ab12", "ex-cd34"]);
    assert_eq!(
        doc["issues"][0]["commit_date"].as_str(),
        Some("2099-03-02T00:00:00Z")
    );
    assert_eq!(
        doc["issues"][0]["subject"].as_str(),
        Some("Latest ex-cd34 ex-ab12")
    );
    let after = a.expect_json(["landed", "--since", "2099-03-02T00:00:00.001Z"]);
    assert_eq!(after["count"].as_i64(), Some(0));
    assert_eq!(after["commits_scanned"].as_i64(), Some(0));
    let one = a.expect_json(["landed", "--limit", "1"]);
    assert_eq!(json_ids(&one["issues"]), ["ex-ab12"]);
    assert_eq!(one["count"].as_i64(), Some(1));
    assert_eq!(one["total"].as_i64(), Some(3));
    assert_eq!(one["has_more"], Json::Bool(true));
    let all = a.expect_json(["landed", "--limit", "0"]);
    assert_eq!(json_ids(&all["issues"]), ["ex-ab12", "ex-cd34", "ex-ef56"]);
    assert_eq!(all["total"].as_i64(), Some(3));
    assert_eq!(all["has_more"], Json::Bool(false));
    let human = a.run(["landed", "--limit", "1"]);
    human.assert_ok();
    assert!(human.stdout.contains("2 issues not shown"));
    assert!(!human.stdout.contains("ex-ef56"));
}

#[test]
fn schema_and_validation_offer_no_write_mode() {
    let (_sandbox, a) = crate::this_build_tracker("audit");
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
    let bad_since = a.run_json(["landed", "--since", "2025-02-29"]);
    bad_since.assert_error_code("VALIDATION");
    assert!(bad_since.stderr.contains("'2025-02-29'"));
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

fn checkout_object(machine: &Machine, oid: &str) -> PathBuf {
    loose_object(&machine.checkout().join(".git"), oid)
}

fn corrupt_object(path: &Path, bytes: &[u8]) {
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        perms.set_mode(0o600);
        std::fs::set_permissions(path, perms).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn promisor_landed(machine: &Machine) -> Invocation<'_> {
    machine
        .cmd(["landed"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
}

fn assert_no_remote_commands(trace: &str) {
    for command in ["git fetch", "git push", "git ls-remote", "git-upload-pack"] {
        assert!(!trace.contains(command), "{trace}");
    }
}

#[test]
fn a_missing_parent_or_tree_in_a_promisor_repository_never_triggers_a_fetch() {
    let (sandbox, a) = with_keys(&["ex-ab12"]);
    empty_commit(a.checkout(), "Absent parent");
    let parent = a.git(&["rev-parse", "HEAD"]);
    empty_commit(a.checkout(), "Reference ex-ab12");
    let tree = a.git(&["rev-parse", "HEAD^{tree}"]);
    let parent_obj = checkout_object(&a, &parent);
    let tree_obj = checkout_object(&a, &tree);
    std::fs::remove_file(&parent_obj).unwrap();
    std::fs::remove_file(&tree_obj).unwrap();
    let trace = sandbox.root().join("landed-trace");
    let doc = promisor_landed(&a)
        .env("GIT_NO_LAZY_FETCH", "0")
        .env("GIT_TRACE", &trace)
        .expect_json();
    assert_eq!(doc["history_incomplete"], Json::Bool(true));
    assert_eq!(doc["commits_scanned"].as_i64(), Some(2));
    assert_eq!(json_ids(&doc["issues"]), ["ex-ab12"]);
    let trace = std::fs::read_to_string(trace).unwrap();
    assert!(trace.contains("--missing=print"), "{trace}");
    assert_no_remote_commands(&trace);
    assert!(!parent_obj.exists());
    assert!(!tree_obj.exists());
}

#[test]
fn corrupt_git_history_fails_with_git_error_instead_of_empty_success() {
    let (_sandbox, a) = with_keys(&["ex-ab12"]);
    empty_commit(a.checkout(), "First ex-ab12");
    let parent = a.git(&["rev-parse", "HEAD"]);
    empty_commit(a.checkout(), "Second");
    corrupt_object(&checkout_object(&a, &parent), b"corrupt-object-bytes");
    a.run_json(["landed"]).assert_error_code("GIT_ERROR");
}
