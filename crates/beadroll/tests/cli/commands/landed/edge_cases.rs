use beadroll_test_support::{Json, Machine, converge, json, json_ids, path_text};

use super::with_keys;
use crate::commands::fixtures::{empty_commit, record};

#[test]
fn prose_hyphen_suffixes_and_unsynced_children_never_fall_back_to_shorter_keys() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "boundaries");
    a.bead(["init", "--prefix", "ex"]);
    let records = vec![
        record("br-account", "Shorter key", json!({})),
        record(
            "br-account-research-fap",
            "Longer closed key",
            json!({"status": "closed"}),
        ),
        record("ex-ab12", "Standard key", json!({})),
        record("ex-ab12.1", "Dotted child", json!({})),
    ];
    let path = sandbox.records("boundaries.jsonl", &records);
    a.bead(["import", path_text(&path)]);
    for msg in [
        "Fix br-account-research-fap.2, br-account-billing, and ex-ab12-v2",
        "Merge branch 'fix/br-account-research-fap.2'",
        "Merge branch 'fix/br-account-research-fap.2-retry'",
        "Merge branch 'fix/ex-ab12.99-retry'",
        "Merge branch 'fix/ex-ab12.99-add-retry'",
    ] {
        empty_commit(a.checkout(), msg);
    }
    assert_eq!(a.expect_json(["landed"])["count"].as_i64(), Some(0));
    empty_commit(a.checkout(), "Merge branch 'fix/ex-ab12.1-add-retry'");
    empty_commit(
        a.checkout(),
        "Merge branch 'fix/ex-ab12-retry' of github.com:org/repo",
    );
    let doc = a.expect_json(["landed"]);
    assert_eq!(json_ids(&doc["issues"]), ["ex-ab12", "ex-ab12.1"]);
    assert_eq!(doc["issues"][0]["match_kind"].as_str(), Some("full_key"));
    assert_eq!(doc["issues"][1]["match_kind"].as_str(), Some("full_key"));
}

#[test]
fn case_collisions_flag_ambiguity_for_full_keys_and_synthesized_short_keys() {
    let (_sandbox, a) = with_keys(&["ex-ab12", "EX-ab12", "ex-cd34", "EX-cd34"]);
    empty_commit(a.checkout(), "Fix EX-AB12");
    let full = a.expect_json(["landed"]);
    assert_eq!(json_ids(&full["issues"]), ["EX-ab12", "ex-ab12"]);
    for row in full["issues"].as_array().unwrap() {
        assert_eq!(row["matched_key"].as_str(), Some("EX-AB12"));
        assert_eq!(row["ambiguous"], Json::Bool(true));
    }
    let human = a.run(["landed"]);
    human.assert_ok();
    assert!(human.stdout.contains("EX-AB12"));
    assert!(human.stdout.contains("differing only by case"));

    empty_commit(a.checkout(), "Merge branch 'fix/cd34-retry'");
    let short = a.expect_json(["landed", "--match-short"]);
    assert_eq!(
        json_ids(&short["issues"]),
        ["EX-cd34", "ex-cd34", "EX-ab12", "ex-ab12"]
    );
    for row in &short["issues"].as_array().unwrap()[..2] {
        assert_eq!(row["match_kind"].as_str(), Some("branch_name"));
        assert_eq!(row["matched_key"].as_str(), Some("cd34"));
        assert_eq!(row["ambiguous"], Json::Bool(true));
    }
}

#[test]
fn unambiguous_renamed_descendant_reports_matched_key_without_ambiguity() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex", "--offline"]);
    let parent = a.create_with("Parent", &["--offline"]);
    a.sync();
    let b = Machine::new(&sandbox, "b").synced();
    let child_a = a.create_with("Child A", &["--parent", &parent, "--offline"]);
    let child_b = b.create_with("Child B", &["--parent", &parent, "--offline"]);
    assert_eq!(child_a, child_b);
    let grandchild = b.create_with("Grandchild B", &["--parent", &child_b, "--offline"]);
    assert_eq!(grandchild, format!("{parent}.1.1"));
    converge(&[&a, &b]);

    empty_commit(a.checkout(), &format!("Fix {grandchild}"));
    let doc = a.expect_json(["landed"]);
    assert_eq!(json_ids(&doc["issues"]), [format!("{parent}.2.1")]);
    let row = &doc["issues"][0];
    assert_eq!(row["matched_key"].as_str(), Some(grandchild.as_str()));
    assert!(row.get("ambiguous").is_none());
    let human = a.run(["landed"]);
    human.assert_ok();
    assert!(human.stdout.contains("matched historical key"));
}

#[test]
fn corrupt_default_branch_tip_fails_with_git_error() {
    let (_sandbox, a) = with_keys(&["ex-ab12"]);
    empty_commit(a.checkout(), "Tip ex-ab12");
    let tip = a.git(&["rev-parse", "HEAD"]);
    let tip_obj = a
        .checkout()
        .join(".git/objects")
        .join(&tip[..2])
        .join(&tip[2..]);
    let mut perms = std::fs::metadata(&tip_obj).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        perms.set_mode(0o600);
        std::fs::set_permissions(&tip_obj, perms).unwrap();
    }
    std::fs::write(&tip_obj, b"corrupt-tip-bytes").unwrap();
    a.run_json(["landed"]).assert_error_code("GIT_ERROR");
}

#[test]
fn missing_committed_config_blob_in_promisor_repo_reports_config_error() {
    let (sandbox, a) = with_keys(&["ex-ab12"]);
    let cfg = a.checkout().join(".beadroll.json");
    std::fs::write(&cfg, "{\"workspace\": \"tracked-ws\"}\n").unwrap();
    a.git(&["add", ".beadroll.json"]);
    a.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "-m",
        "Track config",
    ]);
    let blob = a.git(&["rev-parse", "HEAD:.beadroll.json"]);
    std::fs::remove_file(&cfg).unwrap();
    let blob_obj = a
        .checkout()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    std::fs::remove_file(&blob_obj).unwrap();
    let trace = sandbox.root().join("config-blob-trace");
    let run = a
        .cmd(["landed"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .env("GIT_NO_LAZY_FETCH", "0")
        .env("GIT_TRACE", &trace)
        .run_json();
    run.assert_error_code("CONFIG");
    assert!(run.stderr.contains(".beadroll.json"), "{}", run.stderr);
    let trace = std::fs::read_to_string(trace).unwrap();
    for command in ["git fetch", "git push", "git ls-remote", "git-upload-pack"] {
        assert!(!trace.contains(command), "{trace}");
    }
}

#[test]
fn missing_head_config_blob_does_not_fall_through_to_origin_head() {
    let (_sandbox, a) = with_keys(&["ex-ab12"]);
    let cfg = a.checkout().join(".beadroll.json");
    std::fs::write(&cfg, "{\"workspace\": \"origin-ws\"}\n").unwrap();
    a.git(&["add", ".beadroll.json"]);
    a.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "-m",
        "Origin config",
    ]);
    let origin_commit = a.git(&["rev-parse", "HEAD"]);
    a.git(&["update-ref", "refs/remotes/origin/HEAD", &origin_commit]);
    std::fs::write(&cfg, "{\"workspace\": \"head-ws\"}\n").unwrap();
    a.git(&["add", ".beadroll.json"]);
    a.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "-m",
        "Head config",
    ]);
    let head_blob = a.git(&["rev-parse", "HEAD:.beadroll.json"]);
    std::fs::remove_file(&cfg).unwrap();
    let blob_obj = a
        .checkout()
        .join(".git/objects")
        .join(&head_blob[..2])
        .join(&head_blob[2..]);
    std::fs::remove_file(&blob_obj).unwrap();
    let run = a
        .cmd(["landed"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .run_json();
    run.assert_error_code("CONFIG");
    assert!(run.stderr.contains("HEAD:.beadroll.json"), "{}", run.stderr);

    let sub = a.checkout().join("src");
    std::fs::create_dir(&sub).unwrap();
    let workspace = a.store().file_name().unwrap().to_owned();
    let overridden = a
        .cmd(["landed"])
        .cwd(&sub)
        .env("BEAD_WORKSPACE", workspace)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .expect_json();
    assert_eq!(overridden["default_branch"].as_str(), Some("main"));
}

#[test]
fn git_trace_on_stderr_does_not_break_absent_ref_probes_or_healthy_walks() {
    let (_sandbox, a) = crate::commands::fixtures::local_tracker("trace-check");
    let key = a.create("Traced issue");
    empty_commit(a.checkout(), &format!("Fix {key}"));
    let doc = a.cmd(["landed"]).env("GIT_TRACE", "1").expect_json();
    assert_eq!(json_ids(&doc["issues"]), [key.as_str()]);
}

#[test]
fn landed_outside_git_repository_honors_explicit_workspace_and_reports_no_workspace_without_it() {
    let (sandbox, a) = with_keys(&["ex-ab12"]);
    let outside = sandbox.root().join("outside-git");
    std::fs::create_dir(&outside).unwrap();

    a.cmd(["landed"])
        .cwd(&outside)
        .run_json()
        .assert_error_code("NO_WORKSPACE");

    let workspace = a.store().file_name().unwrap().to_owned();
    let doc = a
        .cmd(["landed"])
        .cwd(&outside)
        .env("BEAD_WORKSPACE", workspace)
        .expect_json();
    assert!(doc.get("default_branch").is_none());
    assert_eq!(doc["commits_scanned"].as_i64(), Some(0));
    assert_eq!(doc["history_incomplete"], Json::Bool(true));
    assert_eq!(doc["history_truncated"], Json::Bool(false));
    assert_eq!(doc["count"].as_i64(), Some(0));
}

#[test]
fn operational_ls_tree_failure_during_committed_config_probe_propagates_git_error() {
    let (_sandbox, a) = with_keys(&["ex-ab12"]);
    let run = a
        .cmd(["landed"])
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_GLOB_PATHSPECS", "1")
        .run_json();
    run.assert_error_code("GIT_ERROR");
}

#[test]
fn corrupt_committed_config_blob_in_promisor_repo_reports_git_error() {
    let (_sandbox, a) = with_keys(&["ex-ab12"]);
    let cfg = a.checkout().join(".beadroll.json");
    std::fs::write(&cfg, "{\"workspace\": \"tracked-ws\"}\n").unwrap();
    a.git(&["add", ".beadroll.json"]);
    a.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "-m",
        "Track config",
    ]);
    let blob = a.git(&["rev-parse", "HEAD:.beadroll.json"]);
    std::fs::remove_file(&cfg).unwrap();
    let blob_obj = a
        .checkout()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    let mut perms = std::fs::metadata(&blob_obj).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        perms.set_mode(0o600);
        std::fs::set_permissions(&blob_obj, perms).unwrap();
    }
    std::fs::write(&blob_obj, b"corrupt-config-blob").unwrap();

    a.cmd(["landed"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .run_json()
        .assert_error_code("GIT_ERROR");

    let workspace = a.store().file_name().unwrap().to_owned();
    a.cmd(["landed"])
        .env("BEAD_WORKSPACE", workspace)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "remote.origin.promisor")
        .env("GIT_CONFIG_VALUE_0", "true")
        .run_json()
        .assert_error_code("GIT_ERROR");
}
