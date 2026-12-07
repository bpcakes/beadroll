use beadroll_test_support::{Json, Machine, code, git, json, parse_json};

#[test]
fn snapshot_strips_origin_queries_from_name_and_prefix_but_keeps_local_names() {
    let sandbox = crate::sandbox();
    let slash_query = Machine::new(&sandbox, "slash-query");
    git(
        [
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/org/repo.git?token=base64/partofsecret",
        ],
        Some(slash_query.checkout()),
    );
    slash_query.bead(["init", "--prefix", "ex", "--offline"]);
    let run = slash_query.run(["snapshot", "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    for secret in ["base64", "partofsecret", "token="] {
        assert!(
            !run.stdout.contains(secret),
            "snapshot leaked {secret:?}: {}",
            run.stdout
        );
    }
    let snapshot = parse_json(&run.stdout).unwrap();
    assert_eq!(snapshot["name"], json!("repo"));
    assert_eq!(snapshot["prefix"], json!("ex"));
    assert_eq!(
        snapshot["remote"],
        json!("https://example.invalid/org/repo.git")
    );

    let default_prefix = Machine::new(&sandbox, "default-prefix");
    git(
        [
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/org/repo.git?token=sample",
        ],
        Some(default_prefix.checkout()),
    );
    default_prefix.bead(["init", "--offline"]);
    let run = default_prefix.run(["snapshot", "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(
        !run.stdout.contains("sample"),
        "snapshot leaked query token in default prefix: {}",
        run.stdout
    );
    let snapshot = parse_json(&run.stdout).unwrap();
    assert_eq!(snapshot["name"], json!("repo"));
    assert_eq!(snapshot["prefix"], json!("repo"));

    let schemeless = Machine::new(&sandbox, "schemeless");
    git(
        [
            "remote",
            "set-url",
            "origin",
            "example.invalid/team/project.git?token=schemelesssecret",
        ],
        Some(schemeless.checkout()),
    );
    schemeless.bead(["init", "--offline"]);
    let run = schemeless.run(["snapshot", "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(
        !run.stdout.contains("schemelesssecret"),
        "snapshot leaked scheme-less query token: {}",
        run.stdout
    );
    let snapshot = parse_json(&run.stdout).unwrap();
    assert_eq!(snapshot["remote"], Json::Null);
    assert_eq!(snapshot["name"], json!("schemeless-main"));

    for dir_name in ["repo#7", "docs.git#7"] {
        let local_dir = sandbox.root().join(dir_name);
        std::fs::create_dir(&local_dir).unwrap();
        git(["init", "-q"], Some(&local_dir));
        let local = Machine::new(&sandbox, &format!("local-{dir_name}"));
        local.cmd(["init", "--offline"]).cwd(&local_dir).json();
        let snapshot = local.cmd(["snapshot"]).cwd(&local_dir).json().unwrap();
        let info = local.cmd(["info"]).cwd(&local_dir).json().unwrap();
        assert_eq!(snapshot["name"], json!(dir_name), "{dir_name}");
        assert_eq!(info["name"], json!(dir_name), "{dir_name}");
        assert_eq!(snapshot["prefix"], info["prefix"], "{dir_name}");
    }
}

#[test]
fn snapshot_keeps_safe_local_tracker_readable_from_another_checkout() {
    let sandbox = crate::sandbox();
    let local_dir = sandbox.root().join("docs.git#7");
    std::fs::create_dir(&local_dir).unwrap();
    git(["init", "-q"], Some(&local_dir));
    let other_dir = sandbox.root().join("other-checkout");
    std::fs::create_dir(&other_dir).unwrap();
    git(["init", "-q"], Some(&other_dir));

    let m = Machine::new(&sandbox, "local-cross");
    let init = m.cmd(["init", "--offline"]).cwd(&local_dir).json().unwrap();
    let local_ws = init["workspace"].as_str().unwrap().to_owned();
    let from_other = m
        .cmd(["snapshot"])
        .cwd(&other_dir)
        .env("BEAD_WORKSPACE", &local_ws)
        .json()
        .unwrap();
    assert_eq!(from_other["name"], json!("docs.git#7"));
    assert_eq!(from_other["prefix"], json!("docs-git-7"));
}

#[test]
fn snapshot_keeps_scp_remote_with_at_sign_in_repository_path() {
    let sandbox = crate::sandbox();
    for (name, scp) in [
        ("scp-scope", "git@host.example:team/@scope/project.git"),
        ("scp-abs-scope", "host.example:/team/@scope/project.git"),
    ] {
        let m = Machine::new(&sandbox, name);
        git(["remote", "set-url", "origin", scp], Some(m.checkout()));
        m.bead(["init", "--offline"]);

        let snapshot = m.bead(["snapshot"]).unwrap();
        assert_eq!(snapshot["remote"], json!(scp), "{scp}");
        assert_eq!(snapshot["name"], json!("project"), "{scp}");
        assert_eq!(snapshot["prefix"], json!("project"), "{scp}");
    }
}

#[test]
fn snapshot_omits_malformed_credential_bearing_remote_but_keeps_remote_id() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex", "--offline"]);

    for (raw, secret) in [
        (
            " https://user:leadingsecret@example.invalid/org/repo.git",
            "leadingsecret",
        ),
        (
            "https:/demo:missingslash@example.invalid/org/repo.git",
            "missingslash",
        ),
        (
            "bad https://user:pass/word@example.invalid/org/repo.git",
            "word",
        ),
    ] {
        let run = a.cmd(["snapshot", "--json"]).env("BEAD_REMOTE", raw).run();
        assert_eq!(run.returncode(), 0, "{}", run.stderr);
        assert!(
            !run.stdout.contains(secret),
            "snapshot leaked {secret:?}: {}",
            run.stdout
        );
        let snapshot = parse_json(&run.stdout).unwrap();
        assert_eq!(snapshot["remote"], Json::Null, "{raw}: {snapshot:?}");
        let remote_id = snapshot["remote_id"].as_str().unwrap_or_default();
        assert!(
            remote_id.starts_with("sha256:"),
            "{raw}: expected remote_id in {snapshot:?}"
        );
    }
}

#[test]
fn snapshot_redacts_conflicting_remote_config_errors() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead([
        "init",
        "--prefix",
        "ex",
        "--offline",
        "--remote",
        "https://example.invalid/remembered.git?access_token=REMEMBEREDSECRET",
    ]);
    let config = a.checkout().join(".beadroll.json");
    std::fs::write(
        &config,
        "{\n \"remote\": \"https://example.invalid/tracked.git?access_token=TRACKEDSECRET\"\n}\n",
    )
    .unwrap();

    let run = a.run(["snapshot", "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    for secret in ["REMEMBEREDSECRET", "TRACKEDSECRET"] {
        assert!(
            !run.stdout.contains(secret),
            "snapshot leaked {secret:?}: {}",
            run.stdout
        );
    }
    let snapshot = parse_json(&run.stdout).unwrap();
    assert_eq!(snapshot["remote"], json!("unknown (CONFIG)"));
    assert_eq!(snapshot["remote_id"], Json::Null);

    let sync_err = a.run(["sync", "--json"]);
    assert_eq!(code(&sync_err), "CONFIG", "{}", sync_err.stderr);
    for secret in ["REMEMBEREDSECRET", "TRACKEDSECRET"] {
        assert!(
            !sync_err.stderr.contains(secret),
            "sync CONFIG leaked {secret:?}: {}",
            sync_err.stderr
        );
    }
}
