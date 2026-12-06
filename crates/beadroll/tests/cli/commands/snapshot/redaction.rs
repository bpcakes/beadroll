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

    let local_dir = sandbox.root().join("repo#7");
    std::fs::create_dir(&local_dir).unwrap();
    git(["init", "-q"], Some(&local_dir));
    let local = Machine::new(&sandbox, "local-hash");
    local
        .cmd(["init", "--prefix", "ex", "--offline"])
        .cwd(&local_dir)
        .json();
    let snapshot = local.cmd(["snapshot"]).cwd(&local_dir).json().unwrap();
    let info = local.cmd(["info"]).cwd(&local_dir).json().unwrap();
    assert_eq!(snapshot["name"], json!("repo#7"));
    assert_eq!(info["name"], json!("repo#7"));
}

#[test]
fn snapshot_redacts_legacy_url_derived_names_without_rewriting_the_journal() {
    let sandbox = crate::sandbox();
    let cases = [
        (
            "legacy-query",
            "https://example.invalid/org/project.git?token=test_only",
            "project.git?token=test_only",
            "test_only",
            "project",
        ),
        (
            "legacy-slash",
            "https://example.invalid/org/project.git?token=base64/partofsecret",
            "partofsecret",
            "partofsecret",
            "project",
        ),
        (
            "synced-query",
            "https://example.invalid/org/project.git",
            "project.git?token=synced_only",
            "synced_only",
            "project",
        ),
    ];

    for (label, origin, stored_name, secret, expected_name) in cases {
        let m = Machine::new(&sandbox, label);
        git(["remote", "set-url", "origin", origin], Some(m.checkout()));
        m.bead(["init", "--prefix", "ex", "--offline"]);
        let before = m.bead(["info"]).unwrap();
        let replica = before["machine"].as_str().unwrap().to_owned();
        let segment = m.store().join("events").join(&replica).join("000001.jsonl");
        let meta_path = m.store().join("meta.json");

        let original_segment = std::fs::read_to_string(&segment).unwrap();
        let legacy_segment = original_segment.replace(
            "\"name\":\"project\"",
            &format!("\"name\":\"{stored_name}\""),
        );
        assert_ne!(legacy_segment, original_segment, "{label}");
        std::fs::write(&segment, &legacy_segment).unwrap();

        let original_meta = std::fs::read_to_string(&meta_path).unwrap();
        let legacy_meta = original_meta.replace(
            "\"name\": \"project\"",
            &format!("\"name\": \"{stored_name}\""),
        );
        assert_ne!(legacy_meta, original_meta, "{label}");
        std::fs::write(&meta_path, &legacy_meta).unwrap();

        let run = m.run(["snapshot", "--json"]);
        assert_eq!(run.returncode(), 0, "{label}: {}", run.stderr);
        assert!(
            !run.stdout.contains(secret),
            "{label}: snapshot leaked {secret:?}: {}",
            run.stdout
        );
        let snapshot = parse_json(&run.stdout).unwrap();
        assert_eq!(snapshot["name"], json!(expected_name), "{label}");
        assert_eq!(std::fs::read_to_string(&segment).unwrap(), legacy_segment);
        assert_eq!(std::fs::read_to_string(&meta_path).unwrap(), legacy_meta);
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
