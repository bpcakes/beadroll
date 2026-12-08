use beadroll_test_support::{Json, Machine, Sandbox, code, git, json, json_ids, parse_json};

use super::fixtures::{linked_record, ok, record};

pub(crate) fn issue(key: &str, priority: i64, parent: Option<&str>) -> Json {
    let mut more = json!({"priority": priority});
    if let (Some(parent), Json::Object(members)) = (parent, &mut more) {
        let edge = json!({"issue_id": key, "depends_on_id": parent, "type": "parent-child",
                          "created_at": "2026-01-01T00:00:00Z", "created_by": "seed"});
        members.insert("dependencies".into(), Json::Array(vec![edge]));
    }
    record(key, &format!("Issue {key}"), more)
}

fn tracker(sandbox: &Sandbox, name: &str, rows: &[Json]) -> Machine {
    published(sandbox, Machine::new(sandbox, name), rows)
}

pub(crate) fn published(sandbox: &Sandbox, machine: Machine, rows: &[Json]) -> Machine {
    machine.bead(["init", "--prefix", "ex"]);
    let export = sandbox.records("issues.jsonl", rows);
    machine.bead(["import", export.to_str().expect("a path")]);
    machine.bead(["sync"]);
    machine
}

pub(crate) fn joined(sandbox: &Sandbox, name: &str) -> Machine {
    let machine = Machine::new(sandbox, name);
    machine.bead(["sync"]);
    machine
}

fn three() -> [Json; 3] {
    [
        issue("ex-1", 1, None),
        issue("ex-2", 2, None),
        issue("ex-3", 3, None),
    ]
}

pub(crate) fn ready(machine: &Machine, scope: &[&str]) -> Vec<String> {
    let args = ["ready"].iter().chain(scope);
    json_ids(&machine.bead(args).expect("ready prints a list"))
}

pub(crate) fn next(machine: &Machine, scope: &[&str]) -> Vec<String> {
    let args = ["claim", "--next"].iter().chain(scope);
    json_ids(&machine.bead(args).expect("claim --next prints a list"))
}

pub(crate) fn holder(machine: &Machine, key: &str) -> Option<String> {
    let shown = machine.show(key);
    let thread = shown.get("claim")?["thread"].as_str();
    Some(thread.expect("a claim's thread").to_owned())
}

fn nothing_claimed(machine: &Machine, keys: &[&str]) -> bool {
    let free = keys.iter().all(|key| {
        let shown = machine.show(key);
        let provisional = shown.get("provisional_claims").and_then(Json::as_array);
        shown.get("claim").is_none() && provisional.is_none_or(<[Json]>::is_empty)
    });
    let info = machine.bead(["info"]).expect("info prints a document");
    free && info["pending_ownership"] == Json::Array(Vec::new())
}

#[test]
fn claim_next_takes_the_first_issue_ready_lists() {
    let sandbox = crate::sandbox();
    let rows = [
        issue("ex-3", 3, None),
        issue("ex-2b", 2, None),
        issue("ex-1", 1, None),
        issue("ex-2a", 2, None),
    ];
    let a = tracker(&sandbox, "a", &rows);
    let mut taken = Vec::new();
    while let Some(first) = ready(&a, &[]).into_iter().next() {
        assert_eq!(next(&a, &[]), std::slice::from_ref(&first));
        assert_eq!(holder(&a, &first).as_deref(), Some("a-thread-0001"));
        taken.push(first);
    }
    assert_eq!(taken, ["ex-1", "ex-2a", "ex-2b", "ex-3"]);
}

#[test]
fn claim_next_with_an_id_takes_from_that_subtree_only() {
    let sandbox = crate::sandbox();
    let rows = [
        issue("ex-out", 0, None),
        record(
            "ex-e",
            "An epic",
            json!({"priority": 1, "issue_type": "epic"}),
        ),
        issue("ex-e.1", 3, Some("ex-e")),
        issue("ex-e.2", 2, Some("ex-e")),
        issue("ex-e.2.1", 4, Some("ex-e.2")),
    ];
    let a = tracker(&sandbox, "a", &rows);
    assert_eq!(ready(&a, &[])[0], "ex-out");
    for expected in ["ex-e.2", "ex-e.1", "ex-e.2.1"] {
        assert_eq!(ready(&a, &["ex-e"])[0], expected);
        assert_eq!(next(&a, &["ex-e"]), [expected]);
    }
    let none = a.run(["claim", "--next", "ex-e"]);
    assert_eq!(none.returncode(), 0, "{}", none.stderr);
    assert_eq!(none.stdout, ok(&a, &["ready", "ex-e"]));
    assert_eq!(next(&a, &["ex-e"]), [] as [&str; 0]);
    assert_eq!(ready(&a, &[]), ["ex-out"]);
    let unknown = a.run(["claim", "--next", "ex-nope", "--json"]);
    assert_eq!(code(&unknown), "ISSUE_NOT_FOUND");
    assert_eq!(holder(&a, "ex-out"), None);
}

#[test]
fn claim_next_passes_over_an_issue_claimed_elsewhere_since_the_last_sync() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    let b = joined(&sandbox, "b");
    b.bead(["claim", "ex-1"]);
    assert_eq!(ready(&a, &[]), ["ex-1", "ex-2", "ex-3"]);
    let taken = a.run(["claim", "--next", "--json"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    assert_eq!(taken.stderr, "");
    let taken = parse_json(&taken.stdout).expect("a list");
    assert_eq!(json_ids(&taken), ["ex-2"]);
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("b-thread-0001"));
    assert_eq!(holder(&a, "ex-2").as_deref(), Some("a-thread-0001"));
    b.bead(["sync"]);
    assert_eq!(holder(&b, "ex-2").as_deref(), Some("a-thread-0001"));
    let c = joined(&sandbox, "c");
    b.bead(["claim", "ex-3"]);
    let refused = c.run(["claim", "ex-3", "--json"]);
    assert_eq!(code(&refused), "ALREADY_CLAIMED");
}

#[test]
fn claim_next_prints_the_claim_line_and_the_issue_as_show_does() {
    let sandbox = crate::sandbox();
    let comment = json!({"id": 7, "issue_id": "ex-1", "author": "reviewer",
                         "text": "start with the tests", "created_at": "2026-01-01T02:00:00Z"});
    let description = "POST /cart adds an item.\n\nSteps:\n1. add the handler\n2. add tests";
    let more = json!({"priority": 1, "description": description,
                      "acceptance_criteria": "A 201 with the cart.", "labels": ["api"],
                      "comments": [comment]});
    let rows = [
        record("ex-1", "Add cart endpoint", more),
        issue("ex-2", 2, None),
    ];
    let a = tracker(&sandbox, "a", &rows);
    let taken = a.run(["claim", "--next"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let shown = ok(&a, &["show", "ex-1"]);
    let line = "Claimed ex-1: Add cart endpoint (confirmed)\n";
    assert_eq!(taken.stdout, format!("{line}{shown}"));
    let texts = "
  description:
  │ POST /cart adds an item.
  │
  │ Steps:
  │ 1. add the handler
  │ 2. add tests
  acceptance_criteria: A 201 with the cart.
";
    for part in [
        "claimed by codex:a-thread-0001",
        texts,
        "start with the tests",
    ] {
        assert!(
            taken.stdout.contains(part),
            "no {part:?} in {}",
            taken.stdout
        );
    }
}

#[test]
fn claim_next_json_is_the_array_claim_answers_with() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    let taken = a.run(["claim", "--next", "--json"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let named = a.run(["claim", "ex-1", "--json"]);
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    assert_eq!(taken.stdout, named.stdout);
    let taken = parse_json(&taken.stdout).expect("a list");
    assert_eq!(json_ids(&taken), ["ex-1"]);
    assert_eq!(taken[0]["status"].as_str(), Some("in_progress"));
    assert_eq!(taken[0]["claim"]["mode"].as_str(), Some("online"));
}

#[test]
fn claim_next_with_nothing_ready_claims_nothing_and_says_so() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &[issue("ex-1", 1, None)]);
    let b = joined(&sandbox, "b");
    b.bead(["claim", "ex-1"]);
    let published = sandbox.remote_journal();
    let none = a.run(["claim", "--next"]);
    assert_eq!(none.returncode(), 0, "{}", none.stderr);
    assert_eq!(none.stderr, "");
    assert_eq!(none.stdout, "Nothing is ready: 1 held (bead claims)\n");
    assert_eq!(none.stdout, ok(&a, &["ready"]));
    assert_eq!(ok(&a, &["claim", "--next", "--json"]), "[]\n");
    assert_eq!(holder(&a, "ex-1").as_deref(), Some("b-thread-0001"));
    assert_eq!(sandbox.remote_journal(), published);
    let info = a.bead(["info"]).expect("info prints a document");
    assert_eq!(info["pending_ownership"], Json::Array(Vec::new()));

    let empty = crate::sandbox();
    let e = Machine::new(&empty, "e");
    e.bead(["init", "--prefix", "ex"]);
    assert_eq!(ok(&e, &["claim", "--next"]), "Nothing is ready\n");
    assert_eq!(ok(&e, &["claim", "--next"]), ok(&e, &["ready"]));
    assert_eq!(ok(&e, &["claim", "--next", "--json"]), "[]\n");
}

#[test]
fn claim_next_with_nothing_ready_says_why_as_ready_does_for_the_same_scope() {
    let sandbox = crate::sandbox();
    let child =
        |key: &str, blocked_by: &[&str]| linked_record(key, json!({}), &["ex-e"], blocked_by);
    let rows = [
        linked_record("ex-e", json!({"issue_type": "epic"}), &[], &[]),
        child("ex-e.1", &["ex-out"]),
        child("ex-e.2", &["ex-e.3"]),
        child("ex-e.3", &[]),
        linked_record("ex-out", json!({}), &[], &[]),
    ];
    let a = tracker(&sandbox, "a", &rows);
    let b = joined(&sandbox, "b");
    b.bead(["claim", "ex-e.3"]);
    assert_eq!(ready(&a, &["ex-e"]), ["ex-e.3"]);
    let none = a.run(["claim", "--next", "ex-e"]);
    assert_eq!(none.returncode(), 0, "{}", none.stderr);
    let why = "Nothing is ready: 2 blocked (bead blocked), 1 held (bead claims)\n";
    assert_eq!(none.stdout, why);
    assert_eq!(none.stdout, ok(&a, &["ready", "ex-e"]));
    assert_eq!(ok(&a, &["claim", "--next", "ex-e", "--json"]), "[]\n");
    assert_eq!(holder(&a, "ex-out"), None);
    assert_eq!(next(&a, &[]), ["ex-out"]);
    let all = "Nothing is ready: 3 blocked (bead blocked), 2 held (bead claims)\n";
    assert_eq!(ok(&a, &["claim", "--next"]), all);
    assert_eq!(ok(&a, &["ready"]), all);
}

#[test]
fn claim_next_passes_over_a_blocked_issue_and_so_prints_no_note_of_blockers() {
    let sandbox = crate::sandbox();
    let rows = [
        linked_record("ex-1", json!({"priority": 0}), &[], &["ex-2"]),
        linked_record("ex-2", json!({"priority": 3}), &[], &[]),
    ];
    let a = tracker(&sandbox, "a", &rows);
    let taken = a.run(["claim", "--next"]);
    assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
    let line = "Claimed ex-2: ex-2 (confirmed)\n";
    assert_eq!(taken.stdout, format!("{line}{}", ok(&a, &["show", "ex-2"])));
    assert!(!taken.stdout.contains("blocked by"), "{}", taken.stdout);
    assert_eq!(a.show("ex-2")["blocked"], Json::Bool(false));
    let why = "Nothing is ready: 1 blocked (bead blocked), 1 held (bead claims)\n";
    assert_eq!(ok(&a, &["claim", "--next"]), why);
    assert_eq!(holder(&a, "ex-1"), None);
    let named = ok(&a, &["claim", "ex-1"]);
    assert!(
        named.contains("ex-1 is blocked by ex-2 (held by "),
        "{named}"
    );
}

#[test]
fn claim_next_stops_as_claim_does_when_the_remote_cannot_be_reached() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    let gone = sandbox.root().join("unreachable.git");
    let gone = gone.to_str().expect("a path");
    let named = a.run(["claim", "ex-1", "--remote", gone, "--json"]);
    let taken = a.run(["claim", "--next", "--remote", gone, "--json"]);
    assert_eq!(code(&named), "REMOTE_UNREACHABLE");
    assert_eq!(code(&taken), "REMOTE_UNREACHABLE");
    assert_eq!(taken.returncode(), 1);
    assert_eq!(taken.stdout, "");
    assert!(nothing_claimed(&a, &["ex-1", "ex-2", "ex-3"]));
    assert_eq!(ready(&a, &[]), ["ex-1", "ex-2", "ex-3"]);
}

#[test]
fn claim_next_refuses_several_ids_and_offline() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    for args in [
        &["claim", "--next", "ex-1", "ex-2", "--json"][..],
        &["claim", "ex-1", "--next", "ex-2", "--json"],
        &["claim", "ex-1", "ex-2", "--next", "--json"],
    ] {
        let refused = a.run(args);
        assert_eq!(refused.returncode(), 2, "{args:?}: {}", refused.stdout);
        assert_eq!(code(&refused), "USAGE", "{args:?}");
        assert!(refused.stderr.contains("'--next'"), "{}", refused.stderr);
    }
    for args in [
        &["claim", "--next", "--offline", "--json"][..],
        &["claim", "--next", "ex-1", "--offline", "--json"],
    ] {
        let refused = a.run(args);
        assert_eq!(refused.returncode(), 1, "{args:?}: {}", refused.stdout);
        assert_eq!(code(&refused), "VALIDATION", "{args:?}");
        assert!(refused.stderr.contains("bead claim ID --offline"));
    }
    assert!(nothing_claimed(&a, &["ex-1", "ex-2", "ex-3"]));
    let missing = a.run(["claim", "--json"]);
    assert_eq!(
        (missing.returncode(), code(&missing).as_str()),
        (2, "USAGE")
    );
    let named = a.bead(["claim", "ex-1", "--offline"]).expect("a list");
    let provisional = named[0]["provisional_claims"].as_array();
    assert_eq!(provisional.map(<[Json]>::len), Some(1));
}

#[test]
fn claim_next_coordinates_with_the_remote_named_or_with_none() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    let b = joined(&sandbox, "b");
    b.bead(["claim", "ex-1"]);
    let origin = sandbox.origin().to_str().expect("a path");
    assert_eq!(next(&a, &["--remote", origin]), ["ex-2"]);
    b.bead(["sync"]);
    assert_eq!(holder(&b, "ex-2").as_deref(), Some("a-thread-0001"));

    let alone = crate::sandbox();
    let l = Machine::new(&alone, "l");
    git(["remote", "remove", "origin"], Some(l.checkout()));
    l.bead(["init", "--prefix", "ex"]);
    let export = alone.records("issues.jsonl", &three());
    l.bead(["import", export.to_str().expect("a path")]);
    let taken = ok(&l, &["claim", "--next"]);
    let line = "Claimed ex-1: Issue ex-1 (local tracker, no remote)\n";
    assert_eq!(taken, format!("{line}{}", ok(&l, &["show", "ex-1"])));
}

#[test]
fn a_claim_by_id_prints_one_line_an_issue() {
    let sandbox = crate::sandbox();
    let a = tracker(&sandbox, "a", &three());
    assert_eq!(
        ok(&a, &["claim", "ex-2"]),
        "Claimed ex-2: Issue ex-2 (confirmed)\n"
    );
    assert_eq!(
        ok(&a, &["claim", "ex-3", "ex-1"]),
        "Claimed ex-3: Issue ex-3 (confirmed)\nClaimed ex-1: Issue ex-1 (confirmed)\n"
    );
}

#[test]
fn claim_next_validates_filters_before_contacting_remote() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "ready item"]);
    let missing = sandbox.root().join("missing-remote.git");
    let missing = missing.to_str().expect("utf8 path");

    let cases: [&[&str]; 4] = [
        &[
            "claim", "--next", "--remote", missing, "--sort", "bogus", "--json",
        ],
        &[
            "claim",
            "--next",
            "--remote",
            missing,
            "--priority",
            "9",
            "--json",
        ],
        &[
            "claim",
            "--next",
            "--remote",
            missing,
            "--max-priority",
            "P9",
            "--json",
        ],
        &[
            "claim",
            "--next",
            "--remote",
            missing,
            "--assignee",
            "   ",
            "--json",
        ],
    ];
    for args in cases {
        let failed = a.cmd(args.iter().copied()).run();
        assert_eq!(failed.returncode(), 1, "{args:?}: {}", failed.stdout);
        assert_eq!(
            code(&failed),
            "VALIDATION",
            "{args:?} must fail VALIDATION before contacting remote: {}",
            failed.stderr
        );
    }
    let pending_dir = a.store().join("pending");
    let pending_count = std::fs::read_dir(&pending_dir)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        pending_count, 0,
        "invalid claim --next filters must leave no pending receipts"
    );
}

#[test]
fn claim_next_rejects_non_claim_accepted_attempt_and_keeps_receipt() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "target"]).expect("created");
    let uid = created["uid"].as_str().expect("uid").to_owned();
    a.bead(["sync"]);

    let cmd_args = ["claim", "--next", "--json"];
    let crashed = a
        .cmd(cmd_args)
        .failpoints("ownership.before-publish=exit(98)")
        .run();
    assert_eq!(crashed.returncode(), 98, "{}", crashed.stderr);

    let pending_dir = a.store().join("pending");
    let receipt = std::fs::read_dir(&pending_dir)
        .expect("pending dir")
        .map(|entry| entry.expect("entry").path())
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("command"))
        .expect("pending receipt");
    let attempt_id = receipt
        .file_stem()
        .expect("stem")
        .to_str()
        .expect("utf8")
        .to_owned();
    let _ = std::fs::remove_file(pending_dir.join(format!("{attempt_id}.json")));

    // Plant a valid-JSON release event under the claim --next receipt's attempt ID.
    let claims_dir = a.store().join("events").join(a.id()).join("claims");
    std::fs::create_dir_all(&claims_dir).expect("claims dir");
    let release_line = format!(
        "{{\"v\":1,\"id\":\"{attempt_id}\",\"replica\":\"{}\",\"deps\":[\"{uid}\"],\
         \"actor\":{{\"agent\":\"codex\",\"thread\":\"a-thread-0001\"}},\"op\":\"release\",\
         \"issue\":\"{uid}\",\"data\":{{}}}}\n",
        a.id()
    );
    std::fs::write(claims_dir.join(format!("{attempt_id}.json")), release_line)
        .expect("write release attempt");

    let retried = a.cmd(cmd_args).run();
    assert_eq!(retried.returncode(), 1, "{}", retried.stdout);
    assert_eq!(code(&retried), "UNRESOLVED", "{}", retried.stderr);
    let err = parse_json(&retried.stderr).expect("error json");
    assert_eq!(
        err["error"]["retryable"],
        Json::Bool(false),
        "non-claim accepted attempt must not be retryable: {err:?}"
    );
    assert!(
        receipt.exists(),
        "receipt must be preserved on UNRESOLVED so retries never claim a second issue"
    );
}
