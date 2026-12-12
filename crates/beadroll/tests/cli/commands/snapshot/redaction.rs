use beadroll_test_support::{Json, Machine, Run, Sandbox, code, git, json, parse_json};

fn local_repo(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    let dir = sandbox.root().join(name);
    std::fs::create_dir(&dir).unwrap();
    git(["init", "-q"], Some(&dir));
    dir
}

fn checked_snapshot(run: &Run, secrets: &[&str]) -> Json {
    run.assert_ok();
    for &secret in secrets {
        assert!(
            !run.stdout.contains(secret),
            "snapshot leaked {secret:?}: {}",
            run.stdout
        );
    }
    parse_json(&run.stdout).unwrap()
}

#[test]
fn snapshot_strips_origin_queries_from_name_and_prefix_but_keeps_local_names() {
    let sandbox = crate::sandbox();
    let snapshot_for = |name: &str, url: &str, init: &[&str], secrets: &[&str]| {
        let machine = Machine::new(&sandbox, name);
        git(
            ["remote", "set-url", "origin", url],
            Some(machine.checkout()),
        );
        machine.bead(init);
        checked_snapshot(&machine.run(["snapshot", "--json"]), secrets)
    };
    let slash_query = snapshot_for(
        "slash-query",
        "https://example.invalid/org/repo.git?token=base64/partofsecret",
        &["init", "--prefix", "ex", "--offline"],
        &["base64", "partofsecret", "token="],
    );
    assert_eq!(slash_query["name"], json!("repo"));
    assert_eq!(slash_query["prefix"], json!("ex"));
    assert_eq!(
        slash_query["remote"],
        json!("https://example.invalid/org/repo.git")
    );

    let default_prefix = snapshot_for(
        "default-prefix",
        "https://example.invalid/org/repo.git?token=sample",
        &["init", "--offline"],
        &["sample"],
    );
    assert_eq!(default_prefix["name"], json!("repo"));
    assert_eq!(default_prefix["prefix"], json!("repo"));

    let schemeless = snapshot_for(
        "schemeless",
        "example.invalid/team/project.git?token=schemelesssecret",
        &["init", "--offline"],
        &["schemelesssecret"],
    );
    assert_eq!(schemeless["remote"], Json::Null);
    assert_eq!(schemeless["name"], json!("schemeless-main"));

    for dir_name in ["repo#7", "docs.git#7"] {
        let local_dir = local_repo(&sandbox, dir_name);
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
    let local_dir = local_repo(&sandbox, "docs.git#7");
    let other_dir = local_repo(&sandbox, "other-checkout");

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
        let snapshot = checked_snapshot(&run, &[secret]);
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
