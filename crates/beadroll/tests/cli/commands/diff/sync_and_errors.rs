use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::json::{Fields, Format, Style, write};
use beadroll_test_support::{Json, Machine, code, parse_json};

use super::super::fixtures::{create, machine, rust_machine};
use super::forge_foreign_issue_key;

const COMPACT: Format = Format {
    style: Style::Compact,
    ascii: true,
    sorted: false,
};

#[test]
fn diff_sync_surfaces_transport_error_for_missing_epic_and_uninitialized_clone() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    create(&a, &["Shared"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let peer_epic = create(&b, &["Peer epic", "-t", "epic"]);
    let peer_uid = b.show(&peer_epic)["uid"].as_str().unwrap().to_owned();

    let missing_epic = a
        .cmd(["diff", "--sync", "--epic", &peer_uid, "--by-uid", "--json"])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    assert_eq!(missing_epic.returncode(), 1, "{}", missing_epic.stdout);
    assert_eq!(
        code(&missing_epic),
        "REMOTE_UNREACHABLE",
        "{}",
        missing_epic.stderr
    );
    let err = parse_json(&missing_epic.stderr).unwrap();
    assert_eq!(err["error"]["retryable"].as_bool(), Some(true), "{err:?}");

    let fresh = crate::rust_only(&sandbox, "fresh");
    let uninit = fresh
        .cmd(["diff", "--sync", "--json"])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    assert_eq!(uninit.returncode(), 1, "{}", uninit.stdout);
    assert_eq!(code(&uninit), "REMOTE_UNREACHABLE", "{}", uninit.stderr);
    let uninit_err = parse_json(&uninit.stderr).unwrap();
    assert_eq!(
        uninit_err["error"]["retryable"].as_bool(),
        Some(true),
        "{uninit_err:?}"
    );
}

#[test]
fn diff_sync_since_fork_invalidated_cursor_reports_replaced_journal_and_rename() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let key = create(&a, &["Published issue"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);

    let (rel, forged) = forge_foreign_issue_key(&a, &b, &key);
    let foreign = b.store().join(&rel);
    let raw = std::fs::read_to_string(&foreign).unwrap();
    let last: Json = parse_json(raw.lines().last().unwrap()).unwrap();
    let extra_id = "01999999-0000-7000-8000-000000000099";
    let extra = Fields::new()
        .with("v", 1)
        .with("id", extra_id)
        .with("replica", last["replica"].as_str().unwrap())
        .with("deps", vec![Json::from(last["id"].as_str().unwrap())])
        .with("actor", Fields::new().with("agent", "test"))
        .with("op", "comment")
        .with("issue", last["issue"].as_str().unwrap())
        .with("data", Fields::new().with("text", "divergent foreign note"))
        .into_value();
    let extra_line = write(&extra, COMPACT).unwrap() + "\n";
    std::fs::write(&foreign, format!("{raw}{extra_line}")).unwrap();

    let cursor = b.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(cursor.contains(extra_id), "{cursor}");

    let out = b.run(["diff", "--sync", "--since", &cursor, "--json"]);
    assert_eq!(out.returncode(), 1, "{}", out.stdout);
    assert_eq!(code(&out), "VALIDATION", "{}", out.stderr);
    let err = parse_json(&out.stderr).unwrap();
    assert_eq!(
        err["error"]["details"]["forked_journals"],
        Json::Array(vec![Json::from(rel)])
    );
    assert!(
        err["error"]["details"]["renamed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| {
                r["from"] == Json::from(forged.as_str()) && r["to"] == Json::from(key.as_str())
            }),
        "{err:?}"
    );
    assert!(
        err["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("forked journal")),
        "{err:?}"
    );
}

#[test]
fn prime_sync_and_diff_sync_report_applied_side_effects_on_remote_refused() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let key = create(&a, &["Published issue"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);

    let hook = sandbox.origin().join("hooks").join("pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho 'refused by policy' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    for cmd in [["prime", "--sync", "--json"], ["diff", "--sync", "--json"]] {
        let (rel, forged) = forge_foreign_issue_key(&a, &b, &key);
        create(&b, &["Offline edit blocked by hook", "--offline"]);
        let out = b.run(cmd);
        assert_eq!(out.returncode(), 1, "{cmd:?}: {}", out.stdout);
        assert_eq!(code(&out), "REMOTE_REFUSED", "{cmd:?}: {}", out.stderr);
        let err = parse_json(&out.stderr).unwrap();
        assert_eq!(
            err["error"]["details"]["forked_journals"],
            Json::Array(vec![Json::from(rel)]),
            "{cmd:?}: {err:?}"
        );
        assert!(
            err["error"]["details"]["renamed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| {
                    r["from"] == Json::from(forged.as_str()) && r["to"] == Json::from(key.as_str())
                }),
            "{cmd:?}: {err:?}"
        );
    }
}

#[test]
fn diff_and_verbose_log_flag_ignored_additive_format1_updates() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let key = create(&a, &["Original title"]);
    let cursor = a.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    let events_dir = a.store().join("events");
    let machine_dir = std::fs::read_dir(&events_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let segment = std::fs::read_dir(&machine_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let raw = std::fs::read_to_string(&segment).unwrap();
    let last: Json = parse_json(raw.lines().last().unwrap()).unwrap();
    let future_set = Fields::new()
        .with("v", 1)
        .with("id", "01999999-0000-7000-8000-000000000123")
        .with("replica", last["replica"].as_str().unwrap())
        .with("deps", vec![Json::from(last["id"].as_str().unwrap())])
        .with("actor", Fields::new().with("agent", "future"))
        .with("op", "set")
        .with("issue", last["issue"].as_str().unwrap())
        .with(
            "data",
            Fields::new().with(
                "fields",
                Fields::new()
                    .with("title", "Unapplied title")
                    .with("future_field", 1),
            ),
        )
        .into_value();
    let line = write(&future_set, COMPACT).unwrap() + "\n";
    std::fs::write(&segment, format!("{raw}{line}")).unwrap();

    assert_eq!(a.show(&key)["title"].as_str(), Some("Original title"));

    let diffed = a.bead(["diff", "--since", &cursor]).unwrap();
    assert_eq!(diffed["count"].as_i64(), Some(1), "{diffed:?}");
    assert!(
        diffed["events"][0]["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("ignored (")),
        "{diffed:?}"
    );
    assert!(
        diffed["issues_touched"].as_array().unwrap().is_empty(),
        "ignored update must not appear in issues_touched: {diffed:?}"
    );
    assert!(
        diffed["integrity"].as_i64().unwrap_or(0) >= 1,
        "local diff must surface integrity count: {diffed:?}"
    );

    let after_cursor = diffed["cursor"].as_str().unwrap().to_owned();
    let fallback_human = a
        .cmd(["diff", "--sync", "--since", &after_cursor])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    fallback_human.assert_ok();
    assert!(
        fallback_human.stdout.contains("integrity problem(s)"),
        "diff --sync fallback human output must retain local integrity warning: {}",
        fallback_human.stdout
    );

    let logged = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    assert!(
        logged[0]["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("ignored (")),
        "{logged:?}"
    );
}

#[test]
fn diff_and_verbose_log_mark_superseded_close_as_ignored() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Contested task"]);
    a.bead(["claim", &key]);
    b.bead(["sync"]);

    b.bead(["takeover", &key, "-r", "taking over"]);
    let cursor = b.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    a.bead(["close", &key, "-r", "late close"]);
    b.bead(["sync"]);

    let diffed = b.bead(["diff", "--since", &cursor]).unwrap();
    assert_eq!(diffed["count"].as_i64(), Some(1), "{diffed:?}");
    assert!(
        diffed["events"][0]["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("ignored (stale close")),
        "{diffed:?}"
    );
    assert!(
        diffed["issues_touched"].as_array().unwrap().is_empty(),
        "superseded close must not appear in issues_touched: {diffed:?}"
    );

    let logged = b.bead(["log", "-v", "--since", &cursor]).unwrap();
    assert!(
        logged[0]["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("ignored (stale close")),
        "{logged:?}"
    );
}
