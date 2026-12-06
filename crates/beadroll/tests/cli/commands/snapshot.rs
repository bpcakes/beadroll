mod consistency;

use beadroll_test_support::{Json, Machine, code, git, json, json_line, parse_json};

pub(super) fn key(answer: Option<Json>) -> String {
    answer.unwrap()["id"].as_str().unwrap().to_owned()
}

pub(super) fn issues(snapshot: &Json) -> Vec<Json> {
    snapshot["issues"].as_array().unwrap().to_vec()
}

fn without_key(issue: &Json, key: &str) -> Json {
    let mut issue = issue.clone();
    if let Json::Object(members) = &mut issue {
        members.shift_remove(key);
    }
    issue
}

#[test]
fn snapshot_says_what_info_says_and_details_every_issue_as_show_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First", "--description", "a body"]));
    let second = key(a.bead(["create", "Second", "--parent", &first]));
    a.bead(["comments", "add", &first, "a note"]);
    let done = key(a.bead(["create", "Done"]));
    a.bead(["close", &done, "--reason", "finished"]);
    let gone = key(a.bead(["create", "Gone"]));
    a.bead(["delete", &gone, "--reason", "not needed"]);

    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    for member in [
        "workspace",
        "path",
        "name",
        "prefix",
        "remote",
        "remote_id",
        "ref",
        "machine",
        "last_sync",
        "events",
        "frontier",
        "pending_ownership",
        "waiting_events",
        "integrity",
    ] {
        assert_eq!(snapshot[member], info[member], "{member}");
    }
    let issues = issues(&snapshot);
    let keys: Vec<String> = (issues.iter())
        .map(|issue| issue["id"].as_str().unwrap().to_owned())
        .collect();
    let mut ordered = keys.clone();
    ordered.sort_unstable();
    assert_eq!(keys, ordered);
    assert_eq!(ordered, {
        let mut made = vec![first, second, done.clone(), gone.clone()];
        made.sort_unstable();
        made
    });
    let mut uids: Vec<&str> = (issues.iter())
        .map(|issue| issue["uid"].as_str().unwrap())
        .collect();
    uids.sort_unstable();
    uids.dedup();
    assert_eq!(uids.len(), issues.len());
    for issue in &issues {
        let members: Vec<&String> = issue.as_object().unwrap().keys().collect();
        assert_eq!(members[..2], ["id", "uid"]);
        if issue["id"] == Json::from(gone.as_str()) {
            assert_eq!(issue["status"], json!("tombstone"));
            continue;
        }
        let shown = a.show(issue["id"].as_str().unwrap());
        if issue["id"] == Json::from(done.as_str()) {
            assert!(shown.get("merged").is_some(), "{shown:?}");
            assert!(issue.get("merged").is_none(), "{issue:?}");
            assert_eq!(without_key(issue, "uid"), without_key(&shown, "merged"));
        } else {
            assert_eq!(without_key(issue, "uid"), shown);
        }
    }
}

#[test]
fn an_issue_keeps_its_uid_when_a_sync_renames_its_key() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let record = json!({"id": "ex-a", "title": "A", "status": "open", "priority": 2,
                        "issue_type": "task", "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z", "created_by": "seed"});
    let export = sandbox.root().join("ext.jsonl");
    std::fs::write(&export, json_line(&record) + "\n").unwrap();
    let export = export.to_str().unwrap();
    a.bead(["import", export]);
    b.bead(["import", export, "--offline"]);
    let uid_of = |machine: &Machine| {
        let issues = issues(&machine.bead(["snapshot"]).unwrap());
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0]["id"], json!("ex-a"));
        issues[0]["uid"].as_str().unwrap().to_owned()
    };
    let (ours, theirs) = (uid_of(&a), uid_of(&b));
    assert_ne!(ours, theirs);
    for machine in [&b, &a] {
        machine.bead(["sync"]);
    }

    let renames = a.bead(["info"]).unwrap()["renamed_keys"].clone();
    let renames = renames.as_array().unwrap();
    assert_eq!(renames.len(), 1, "{renames:?}");
    let renamed = renames[0]["uid"].as_str().unwrap().to_owned();
    let kept = if renamed == ours {
        &theirs
    } else {
        assert_eq!(renamed, theirs);
        &ours
    };
    for machine in [&a, &b] {
        let after = issues(&machine.bead(["snapshot"]).unwrap());
        let key_of = |uid: &str| {
            (after.iter())
                .find(|issue| issue["uid"] == Json::from(uid))
                .map(|issue| issue["id"].clone())
        };
        assert_eq!(key_of(&renamed), Some(renames[0]["to"].clone()));
        assert_eq!(key_of(kept), Some(json!("ex-a")));
    }
}

#[test]
fn snapshot_before_any_tracker_is_not_initialized() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    assert_eq!(code(&a.run(["snapshot", "--json"])), "NOT_INITIALIZED");
}

#[test]
fn snapshot_reads_the_journal_when_its_text_file_is_gone() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First", "--description", "a body"]));
    a.bead(["comments", "add", &first, "a note"]);
    let before = a.bead(["snapshot"]).unwrap();
    let texts = a.store().join("projection-texts");
    assert!(texts.exists(), "{}", texts.display());
    std::fs::remove_file(&texts).unwrap();
    let after = a.bead(["snapshot"]).unwrap();
    assert_eq!(after, before);
    assert_eq!(issues(&after)[0]["description"], json!("a body"));
    assert!(texts.exists(), "snapshot rebuilt {}", texts.display());
}

#[test]
fn snapshot_lists_the_attempts_awaiting_the_remote_as_info_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let first = key(a.bead(["create", "First"]));
    assert_eq!(
        a.bead(["snapshot"]).unwrap()["pending_ownership"],
        json!([])
    );
    let stopped = (a.cmd(["claim", &first]))
        .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
        .run();
    assert_eq!(stopped.returncode(), 99, "{}", stopped.stderr);
    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(snapshot["pending_ownership"], info["pending_ownership"]);
    assert_eq!(
        (snapshot["pending_ownership"].as_array()).map(<[Json]>::len),
        Some(1)
    );
}

#[test]
fn snapshot_reports_quarantined_events_under_integrity_as_info_does() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let first = key(a.bead(["create", "First"]));
    let before = a.bead(["snapshot"]).unwrap();
    let replica = before["machine"].as_str().unwrap().to_owned();
    let head = before["frontier"][0].as_str().unwrap().to_owned();
    let uid = issues(&before)[0]["uid"].as_str().unwrap().to_owned();
    let segment = a.store().join("events").join(&replica).join("000001.jsonl");
    let unknown = json!({
        "v": 1,
        "id": "019fffff-ffff-7fff-8000-000000000001",
        "replica": replica,
        "deps": [head],
        "actor": {"name": "future"},
        "op": "future_op",
        "issue": uid,
        "data": {}
    });
    let mut contents = std::fs::read_to_string(&segment).unwrap();
    contents.push_str(&json_line(&unknown));
    contents.push('\n');
    std::fs::write(&segment, contents).unwrap();

    let snapshot = a.bead(["snapshot"]).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(snapshot["integrity"], info["integrity"]);
    assert_eq!(
        snapshot["integrity"].as_array().map(<[Json]>::len),
        Some(1),
        "{snapshot:?}"
    );
    assert_eq!(snapshot["waiting_events"], json!(0));
    assert_eq!(issues(&snapshot)[0]["id"], Json::from(first.as_str()));
}

#[test]
fn human_snapshot_reports_summary_without_reading_text_cache() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "First", "--description", "a body"]);
    a.bead(["snapshot"]).unwrap();

    let texts = a.store().join("projection-texts");
    assert!(texts.exists(), "{}", texts.display());
    std::fs::remove_file(&texts).unwrap();

    let human = a.run(["snapshot"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert!(human.stdout.contains("issues: 1"), "{}", human.stdout);
    assert!(
        !texts.exists(),
        "human snapshot should not need or rebuild {}",
        texts.display()
    );
}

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
fn snapshot_fails_with_path_when_meta_json_is_corrupt() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "Synced"]);
    a.bead(["sync"]);
    let healthy = a.bead(["snapshot"]).unwrap();
    assert!(healthy.get("unpublished").is_none(), "{healthy:?}");

    let meta = a.store().join("meta.json");
    std::fs::write(&meta, "{").unwrap();

    let plain = a.run(["snapshot", "--json"]);
    assert_eq!(code(&plain), "IO", "{}", plain.stderr);
    assert!(plain.stderr.contains("meta.json"), "{}", plain.stderr);

    let with_env = a
        .cmd(["snapshot", "--json"])
        .env("BEAD_REMOTE", sandbox.origin())
        .run();
    assert_eq!(code(&with_env), "IO", "{}", with_env.stderr);
    assert!(with_env.stderr.contains("meta.json"), "{}", with_env.stderr);

    let tracked = a.checkout().join(".beadroll.json");
    let origin_text = sandbox.origin().to_str().unwrap();
    std::fs::write(
        &tracked,
        format!("{{\n \"remote\": \"{origin_text}\"\n}}\n"),
    )
    .unwrap();
    let with_tracked = a.run(["snapshot", "--json"]);
    assert_eq!(code(&with_tracked), "IO", "{}", with_tracked.stderr);
    assert!(
        with_tracked.stderr.contains("meta.json"),
        "{}",
        with_tracked.stderr
    );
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
