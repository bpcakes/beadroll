use std::path::Path;

use beadroll_core::text::is_space;
use beadroll_test_support::{
    Json, Machine, Sandbox, code, json, json_id, json_ids, json_line, parse_json,
};

struct CompatSetup {
    sandbox: Sandbox,
    a: Machine,
    x: String,
    y: String,
}

fn set_up() -> CompatSetup {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "compat");
    a.bead(["init", "--prefix", "ex"]);
    let x = json_id(&a.bead(["create", "Issue X"]).unwrap());
    let y = json_id(&a.bead(["create", "Issue Y"]).unwrap());
    CompatSetup { sandbox, a, x, y }
}

fn record(export: &str, key: &str) -> Json {
    export
        .lines()
        .map(|line| parse_json(line).unwrap())
        .find(|r| r["id"].as_str() == Some(key))
        .unwrap_or_else(|| panic!("no {key} in the export: {export}"))
}

#[test]
fn global_json_actor_positions() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    for args in [
        &["--json", "--actor", "reviewer", "info"][..],
        &["info", "--json", "--actor", "reviewer"],
        &["--actor=reviewer", "info", "--json"],
        &["info", "--actor=reviewer", "--json"],
    ] {
        let result = a.run(args);
        assert_eq!(result.returncode(), 0, "{args:?}: {}", result.stderr);
        let info = parse_json(&result.stdout).unwrap();
        assert_eq!(info["actor"]["name"].as_str(), Some("reviewer"), "{args:?}");
    }

    let repeated = a.run([
        "--actor",
        "first",
        "info",
        "--actor=second",
        "--color=never",
        "--json",
    ]);
    assert_eq!(repeated.returncode(), 0, "{}", repeated.stderr);
    let info = parse_json(&repeated.stdout).unwrap();
    assert_eq!(info["actor"]["name"].as_str(), Some("second"));

    let missing_actor = a.run(["info", "--actor", "--json"]);
    assert_eq!(missing_actor.returncode(), 2, "{}", missing_actor.stdout);
    assert_eq!(code(&missing_actor), "USAGE");

    let sub_help_json = a.run(["create", "--help", "--json"]);
    assert_eq!(sub_help_json.returncode(), 0, "{}", sub_help_json.stderr);
    let help_via_flag = parse_json(&sub_help_json.stdout).unwrap();
    let help_via_cmd = a.bead(["help", "create"]).unwrap();
    assert_eq!(help_via_flag, help_via_cmd);
}

#[test]
fn option_values_resembling_global_flags_are_not_stolen() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    let offline_actor = a.run([
        "--actor",
        "alice",
        "create",
        "Task A",
        "-d",
        "--actor=bob",
        "--offline",
        "--json",
    ]);
    assert_eq!(offline_actor.returncode(), 0, "{}", offline_actor.stderr);
    let made = parse_json(&offline_actor.stdout).unwrap();
    assert_eq!(made["description"].as_str(), Some("--actor=bob"));
    assert_eq!(made["created_by"].as_str(), Some("alice"));
    assert_eq!(made["unpublished"].as_i64(), Some(1));

    let offline_color = a.run([
        "create",
        "Task B",
        "-d",
        "--color=always",
        "--offline",
        "--json",
    ]);
    assert_eq!(offline_color.returncode(), 0, "{}", offline_color.stderr);
    let made_b = parse_json(&offline_color.stdout).unwrap();
    assert_eq!(made_b["description"].as_str(), Some("--color=always"));
    assert_eq!(made_b["unpublished"].as_i64(), Some(2));

    let offline_json = a.run(["create", "Task C", "-d", "--json", "--offline"]);
    assert_eq!(offline_json.returncode(), 0, "{}", offline_json.stderr);
    assert!(
        offline_json.stdout.contains("Created "),
        "expected human output, got: {}",
        offline_json.stdout
    );
    assert!(
        offline_json.stdout.contains("not yet published"),
        "expected offline creation, got: {}",
        offline_json.stdout
    );
    let listed = a.bead(["list", "--all"]).unwrap();
    let task_c_id = listed["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["title"].as_str() == Some("Task C"))
        .and_then(|row| row["id"].as_str())
        .expect("Task C created");
    assert_eq!(a.show(task_c_id)["description"].as_str(), Some("--json"));

    let abbrev_value = a.run([
        "--actor",
        "alice",
        "create",
        "Task D",
        "-d",
        "--act=bob",
        "--offline",
        "--json",
    ]);
    assert_eq!(abbrev_value.returncode(), 0, "{}", abbrev_value.stderr);
    let made_d = parse_json(&abbrev_value.stdout).unwrap();
    assert_eq!(made_d["description"].as_str(), Some("--act=bob"));
    assert_eq!(made_d["created_by"].as_str(), Some("alice"));
}

#[test]
fn abbreviated_global_flags_are_refused_without_mutating_the_tracker() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    let before = a.export();

    for argv in [
        &["--act", "alice", "create", "Refused", "--offline"][..],
        &["create", "Refused", "--act=alice", "--offline"],
        &["--js", "--version"],
        &["--js", "--help"],
        &["--js", "show"],
        &["--act", "list", "create", "--help"],
        &["--col=always", "info"],
    ] {
        let result = a.run(argv);
        assert_eq!(
            result.returncode(),
            2,
            "{argv:?}: stdout={} stderr={}",
            result.stdout,
            result.stderr
        );
        assert_eq!(result.stdout, "", "{argv:?}");
    }

    let json_refused = a.run(["--json", "--act", "alice", "info"]);
    assert_eq!(json_refused.returncode(), 2, "{}", json_refused.stderr);
    assert_eq!(code(&json_refused), "USAGE");

    assert_eq!(a.export(), before);
}

#[test]
fn description_stdin_multi_id_and_filters() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        x,
        y,
    } = set_up();
    let p = a
        .cmd(["update", &x, &y, "--description-file", "-", "--json"])
        .stdin("multiline\nbody\n")
        .run();
    assert_eq!(p.returncode(), 0, "{}", p.stderr);
    let updated = parse_json(&p.stdout).unwrap();
    let descriptions: Vec<Option<&str>> = updated
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["description"].as_str())
        .collect();
    assert_eq!(descriptions, [Some("multiline\nbody\n"); 2]);
    a.bead([
        "update",
        &x,
        "--add-label",
        "red,green",
        "--priority",
        "0",
        "--assignee",
        "reviewer",
        "--type",
        "bug",
    ]);
    assert_eq!(a.bead(["list", "--limit", "0"]).unwrap()["total"], json!(2));
    let filtered = a
        .bead([
            "list",
            "--label",
            "red",
            "--label",
            "green",
            "--priority",
            "0",
            "--assignee",
            "reviewer",
            "--type",
            "bug",
            "--title-contains",
            "x",
        ])
        .unwrap();
    assert_eq!(json_ids(&filtered["issues"]), std::slice::from_ref(&x));
    assert_eq!(json_ids(&a.bead(["show", &x, &y]).unwrap()), [x, y]);
}

#[test]
fn multi_id_update_rolls_back_on_missing_issue() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        x,
        ..
    } = set_up();
    let before = a.export();
    let p = a.run(["update", &x, "missing", "--title", "changed", "--json"]);
    assert_eq!(p.returncode(), 1);
    assert_eq!(code(&p), "ISSUE_NOT_FOUND");
    assert_eq!(a.export(), before);
}

#[test]
fn domain_error_json_envelope() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    let p = a.run(["show", "missing", "--json"]);
    assert_eq!(p.returncode(), 1);
    assert_eq!(p.stdout, "");
    assert_eq!(code(&p), "ISSUE_NOT_FOUND");
}

#[test]
fn parser_error_json_envelope() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    let p = a.run(["show", "--json"]);
    assert_eq!(p.returncode(), 2);
    assert_eq!(p.stdout, "");
    assert!(
        p.stderr.trim_start_matches(is_space).starts_with('{'),
        "parser errors bypass JSON error envelope: {}",
        p.stderr
    );
    assert!(parse_json(&p.stderr).unwrap().get("error").is_some());
}

#[test]
fn global_options_respect_end_of_options() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        ..
    } = set_up();
    let p = a.run(["create", "--", "--json"]);
    assert_eq!(
        p.returncode(),
        0,
        "literal --json title was consumed: {}",
        p.stderr
    );
    let listed = a.bead(["list"]).unwrap();
    let titles: Vec<Option<&str>> = listed["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str())
        .collect();
    assert!(titles.contains(&Some("--json")), "{titles:?}");
}

#[test]
fn claiming_update_validates_parent_before_committing_claim() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        x,
        ..
    } = set_up();
    let p = a.run(["update", &x, "--claim", "--parent", "missing", "--json"]);
    assert_ne!(p.returncode(), 0);
    assert_eq!(code(&p), "ISSUE_NOT_FOUND", "{}", p.stderr);
    assert!(
        a.show(&x).get("claim").is_none(),
        "failed update left an accepted online claim behind"
    );
}

#[test]
fn workspace_config_cannot_escape_home() {
    let CompatSetup { sandbox, a, .. } = set_up();
    let absolute = sandbox.root().join("escaped-absolute");
    for wid in [absolute.to_str().unwrap(), "../escaped-relative"] {
        let config = json_line(&json!({ "workspace": wid }));
        std::fs::write(a.checkout().join(".beadroll.json"), config).unwrap();
        let p = a.run(["init", "--prefix", "evil", "--json"]);
        assert_ne!(
            p.returncode(),
            0,
            "{wid}: workspace id wrote outside BEAD_HOME: {}",
            p.stdout
        );
        assert_eq!(code(&p), "CONFIG", "{wid}");
    }
    assert!(!absolute.exists(), "{}", absolute.display());
    assert!(
        !a.home().join("../escaped-relative").exists(),
        "../escaped-relative"
    );
}

#[test]
fn changed_workspace_config_does_not_delete_old_store() {
    let CompatSetup {
        sandbox: _sandbox,
        a,
        x,
        ..
    } = set_up();
    let before = a.store();
    let saved = a.export();
    let config = a.checkout().join(".beadroll.json");
    let second = json_line(&json!({ "workspace": "second-workspace" }));
    std::fs::write(&config, second).unwrap();
    let p = a.run(["show", &x, "--json"]);
    assert_eq!(code(&p), "NOT_INITIALIZED");
    std::fs::remove_file(&config).unwrap();
    assert_eq!(a.store(), before);
    assert_eq!(a.export(), saved);
}

#[test]
fn import_preserves_dependency_metadata_extra_and_tombstone_mutation() {
    let CompatSetup { sandbox, a, x, .. } = set_up();
    let src = sandbox.root().join("import.jsonl");
    let rec = json!({
        "id": "ex-z", "title": "imported", "status": "open", "priority": 2,
        "issue_type": "task", "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z", "created_by": "audit", "future": {"kept": true},
        "dependencies": [{
            "issue_id": "ex-z", "depends_on_id": (x.as_str()), "type": "blocks",
            "created_at": "2026-01-01T00:00:00Z", "created_by": "audit",
            "metadata": "{\"kept\":true}", "thread_id": "meta-thread"
        }]
    });
    std::fs::write(&src, json_line(&rec) + "\n").unwrap();
    a.bead(["import", src.to_str().unwrap()]);
    a.bead(["delete", "ex-z", "--reason", "duplicate"]);
    let got = record(&a.export(), "ex-z");
    assert_eq!(got["future"], json!({"kept": true}));
    assert_eq!(got["dependencies"], rec["dependencies"]);
    assert_eq!(got["status"], json!("tombstone"));
    assert_eq!(got["delete_reason"], json!("duplicate"));
}

#[test]
fn imported_comment_zero_id_roundtrips() {
    let CompatSetup { sandbox, a, .. } = set_up();
    let src = sandbox.root().join("comment-zero.jsonl");
    let rec = json!({"id": "ex-z", "title": "zero comment", "comments": [{
        "id": 0, "author": "audit", "text": "zero", "created_at": "2026-01-01T00:00:00Z"
    }]});
    std::fs::write(&src, json_line(&rec) + "\n").unwrap();
    a.bead(["import", src.to_str().unwrap()]);
    let p = a.run(["export"]);
    assert_eq!(p.returncode(), 0, "{}", p.stderr);
    assert_eq!(record(&p.stdout, "ex-z")["comments"][0]["id"], json!(0));
}

#[test]
fn metadata_excludes_local_machine_identifiers() {
    let CompatSetup { sandbox, a, x, .. } = set_up();
    a.bead(["comments", "add", &x, "synthetic comment"]);
    let forbidden = [
        user_home(),
        sandbox.root().to_str().unwrap().to_owned(),
        hostname(),
        format!("{}@", user()),
    ];
    let events = journal_events(&a.store());
    assert!(
        !events.is_empty(),
        "no event read from the store's journals"
    );
    for event in events {
        let mut metadata = event.as_object().unwrap().clone();
        metadata.shift_remove("data");
        let text = json_line(&Json::from(metadata));
        for word in &forbidden {
            assert!(!text.contains(word.as_str()), "{word:?} in {text}");
        }
        let replica = event["replica"].as_str().unwrap();
        let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        assert!(
            replica.len() == 8 && replica.bytes().all(hex),
            "replica {replica:?} is not 8 lowercase hex digits"
        );
    }
}

fn journal_events(store: &Path) -> Vec<Json> {
    let mut events = Vec::new();
    for replica in std::fs::read_dir(store.join("events")).unwrap() {
        let Ok(segments) = std::fs::read_dir(replica.unwrap().path()) else {
            continue;
        };
        for segment in segments {
            let path = segment.unwrap().path();
            if path.to_str().unwrap().ends_with(".jsonl") {
                let text = std::fs::read_to_string(&path).unwrap();
                events.extend(text.lines().map(|line| parse_json(line).unwrap()));
            }
        }
    }
    events
}

fn user_home() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| {
        let user = nix::unistd::User::from_uid(nix::unistd::Uid::current());
        user.unwrap().unwrap().dir.to_str().unwrap().to_owned()
    });
    match home.trim_end_matches('/') {
        "" => "/".to_owned(),
        home => home.to_owned(),
    }
}

fn hostname() -> String {
    let name = rustix::system::uname();
    name.nodename().to_string_lossy().into_owned()
}

fn user() -> String {
    ["LOGNAME", "USER", "LNAME", "USERNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| {
            let user = nix::unistd::User::from_uid(nix::unistd::Uid::current());
            user.unwrap().unwrap().name
        })
}
