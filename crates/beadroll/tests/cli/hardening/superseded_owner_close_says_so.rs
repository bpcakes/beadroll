use beadroll_test_support::{Json, Machine, git, json, parse_json};

#[test]
fn close_superseded_by_a_takeover_does_not_answer_closed() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "so"]);
    let created = a.bead(["create", "x"]).expect("the created issue");
    let key = created["id"].as_str().expect("an id").to_owned();
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["claim", &key]);
    b.bead(["sync"]);
    b.bead(["takeover", &key, "--reason", "a looked dead"]);
    let closed = a.run(["close", &key, "--reason", "done", "--json"]);
    let shown = a.show(&key);
    let stale: Vec<String> = shown.get("stale").map_or_else(Vec::new, |stale| {
        let entries = stale.as_array().expect("stale is a list");
        let op =
            |entry: &beadroll_test_support::Json| entry["op"].as_str().expect("an op").to_owned();
        entries.iter().map(op).collect()
    });
    let status = shown["status"].as_str().expect("a status");
    assert_eq!((status, stale), ("in_progress", vec!["close".to_owned()]));
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    let result = parse_json(&closed.stdout).expect("close printed JSON");
    assert_ne!(
        result[0]["status"].as_str(),
        Some("closed"),
        "the close answered closed, yet it was superseded and ignored: {}",
        closed.stdout
    );
    let said = result[0]["superseded"].as_str().unwrap_or_default();
    assert!(
        said.contains("another owner took over"),
        "{}",
        closed.stdout
    );
}

#[test]
fn a_close_replay_ignores_is_superseded_with_nothing_published() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    git(["remote", "remove", "origin"], Some(a.checkout()));
    a.bead(["init", "--prefix", "so"]);
    let key = a.bead(["create", "x"]).expect("the created issue")["id"]
        .as_str()
        .expect("an id")
        .to_owned();
    a.bead(["claim", &key]);
    let shown = a.show(&key);
    let claim = shown["claim"]["id"].as_str().expect("a claim").to_owned();
    let segment = a.store().join("events").join(a.id()).join("000001.jsonl");
    let journal = std::fs::read_to_string(&segment).expect("a's journal");
    let created = journal.lines().last().expect("a record");
    let issue = parse_json(created).expect("an event")["issue"]
        .as_str()
        .expect("an issue")
        .to_owned();
    let (one, two) = (
        beadroll_test_support::events::id_at(1_790_000_000_001, 1),
        beadroll_test_support::events::id_at(1_790_000_000_002, 2),
    );
    let said = |id: &str, deps: Vec<&str>| -> Json {
        let deps: Vec<Json> = deps.into_iter().map(Json::from).collect();
        json!({
            "v": 1, "id": id, "replica": "0000000f", "deps": deps,
            "actor": {"agent": "test", "thread": "f"},
            "op": "comment", "issue": (issue.as_str()), "data": {"text": "waits"}
        })
    };
    let lines = [said(&one, vec![&claim, &two]), said(&two, vec![&one])];
    let folder = a.store().join("events").join("0000000f");
    beadroll_store::private_dir(&folder, &beadroll_store::Failpoints::none())
        .expect("the foreign journal's folder");
    let text = beadroll_store::encode_events(&lines).expect("journal lines");
    std::fs::write(folder.join("000001.jsonl"), text).expect("the foreign journal");
    let closed = (a.cmd(["close", &key, "--json"]))
        .env("BEAD_FAILPOINTS", "clock=offset(-1d)")
        .run();
    assert_eq!(closed.returncode(), 0, "{}", closed.stderr);
    assert_eq!(a.show(&key)["status"].as_str(), Some("in_progress"));
    let result = parse_json(&closed.stdout).expect("close printed JSON");
    assert!(
        result[0]["superseded"].as_str().is_some(),
        "{}",
        closed.stdout
    );
    assert_eq!(
        result[0]["status"].as_str(),
        Some("in_progress"),
        "{}",
        closed.stdout
    );
}
