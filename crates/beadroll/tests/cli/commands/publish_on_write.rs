use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, git, json, json_line, parse_json, printed_id,
};

fn set_up(sandbox: &Sandbox) -> (Machine, Machine) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let b = Machine::new(sandbox, "b");
    b.bead(["sync"]);
    (a, b)
}

fn listed(machine: &Machine, field: &str) -> Vec<String> {
    let list = machine.bead(["list"]).unwrap();
    let issues = list["issues"].as_array().unwrap();
    issues
        .iter()
        .map(|i| i[field].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn writes_reach_the_other_machine_without_the_writer_syncing() {
    let sandbox = crate::sandbox();
    let (a, b) = set_up(&sandbox);
    let x = printed_id(a.bead(["create", "x"]));
    a.bead(["comments", "add", &x, "note"]);
    let y = printed_id(a.bead(["create", "y"]));
    a.bead(["dep", "add", &y, &x]);
    a.bead(["update", &x, "--title", "x renamed"]);
    b.bead(["sync"]);
    assert_eq!(b.show(&x)["title"].as_str(), Some("x renamed"));
    let shown = b.show(&x);
    let comments: Vec<&str> = shown["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["text"].as_str().unwrap())
        .collect();
    assert_eq!(comments, ["note"]);
    let blocked = b.bead(["blocked"]).unwrap();
    assert_eq!(blocked[0]["id"].as_str(), Some(y.as_str()));
    assert!(a.bead(["info"]).unwrap().get("unpublished").is_none());
}

#[test]
fn offline_keeps_it_local_and_says_so_until_the_next_publish() {
    let sandbox = crate::sandbox();
    let (a, b) = set_up(&sandbox);
    let made = a.run(["create", "local", "--offline", "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let made = parse_json(&made.stdout).unwrap();
    assert_eq!(made["unpublished"].as_i64(), Some(1));
    let human = a.run(["create", "also local", "--offline"]);
    assert_eq!(
        human.stdout.trim().lines().last(),
        Some("2 events not yet published: bead sync")
    );
    assert_eq!(a.bead(["info"]).unwrap()["unpublished"].as_i64(), Some(2));
    assert_eq!(a.bead(["list"]).unwrap()["unpublished"].as_i64(), Some(2));
    let ready = a.bead(["ready"]).unwrap();
    let ready = ready.as_array().expect("ready prints a list");
    assert_eq!(ready.len(), 2);
    assert!(ready.iter().all(|issue| issue.get("unpublished").is_none()));
    b.bead(["sync"]);
    assert_eq!(b.bead(["list"]).unwrap()["issues"], Json::Array(Vec::new()));
    a.bead(["create", "published, and the two before it with it"]);
    assert!(a.bead(["info"]).unwrap().get("unpublished").is_none());
    b.bead(["sync"]);
    let list = b.bead(["list"]).unwrap();
    assert_eq!(list["issues"].as_array().unwrap().len(), 3);
}

#[test]
fn an_unreachable_remote_never_fails_a_write() {
    let sandbox = crate::sandbox();
    let (a, b) = set_up(&sandbox);
    let aside = sandbox.origin().with_file_name("origin.away");
    std::fs::rename(sandbox.origin(), &aside).unwrap();
    let made = a.run(["create", "while away", "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    assert_eq!(
        parse_json(&made.stdout).unwrap()["unpublished"].as_i64(),
        Some(1)
    );
    let text = a.run(["create", "still away"]).stdout;
    assert!(text.contains("not yet published"), "{text}");
    std::fs::rename(&aside, sandbox.origin()).unwrap();
    let synced = a.bead(["sync"]).unwrap();
    assert_eq!(synced["pushed"].as_i64(), Some(2));
    b.bead(["sync"]);
    let mut titles = listed(&b, "title");
    titles.sort_unstable();
    assert_eq!(titles, ["still away", "while away"]);
}

#[test]
fn a_failed_publish_of_an_ended_claim_is_said_once_and_not_tried_again() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let tip = || sandbox.remote_journal();
    let endings: [&[&str]; 3] = [
        &["close", "-r", "done"],
        &["delete"],
        &["update", "--status", "closed"],
    ];
    for ending in endings {
        let key = printed_id(a.bead(["create", "held"]));
        a.bead(["claim", &key]);
        let before = tip();
        let (verb, rest) = ending.split_first().unwrap();
        let run = a
            .cmd([*verb, key.as_str()].iter().chain(rest))
            .env(
                "BEAD_FAILPOINTS",
                "publish.result=error(REMOTE_UNREACHABLE)",
            )
            .run();
        assert_eq!(run.returncode(), 0, "{ending:?}: {}", run.stderr);
        let said = "recorded locally, not yet published (REMOTE_UNREACHABLE)";
        assert_eq!(
            run.stdout.matches(said).count(),
            1,
            "{ending:?}: {}",
            run.stdout
        );
        assert_eq!(
            run.stdout.trim().lines().last(),
            Some("1 event not yet published: bead sync"),
            "{ending:?}"
        );
        assert_eq!(tip(), before, "{ending:?}: the remote was tried again");
        a.bead(["sync"]);
        assert_ne!(tip(), before, "{ending:?}");
    }
}

#[test]
fn a_failed_publish_of_a_child_is_said_once_and_counted() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let parent = printed_id(a.bead(["create", "parent"]));
    let before = sandbox.remote_journal();
    let failing = (
        "BEAD_FAILPOINTS",
        "publish.result=error(REMOTE_UNREACHABLE)",
    );
    let said = "recorded locally, not yet published (REMOTE_UNREACHABLE)";
    let made = (a.cmd(["create", "child", "--parent", &parent, "--json"]))
        .env(failing.0, failing.1)
        .run();
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let made = parse_json(&made.stdout).unwrap();
    assert_eq!(made["unpublished"].as_i64(), Some(2), "{made:?}");
    let text = (a.cmd(["create", "another", "--parent", &parent]))
        .env(failing.0, failing.1)
        .run();
    assert_eq!(text.returncode(), 0, "{}", text.stderr);
    assert_eq!(text.stdout.matches(said).count(), 1, "{}", text.stdout);
    assert_eq!(
        text.stdout.trim().lines().last(),
        Some("4 events not yet published: bead sync")
    );
    assert_eq!(
        sandbox.remote_journal(),
        before,
        "the remote was tried again"
    );
}

#[test]
fn a_child_whose_remote_cannot_be_chosen_says_so_in_json() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let parent = printed_id(a.bead(["create", "parent"]));
    let other = sandbox.bare("other.git");
    a.bead(["sync", "--remote", other.to_str().unwrap()]);
    let elsewhere = sandbox.root().join("elsewhere.git");
    let elsewhere = elsewhere.to_str().unwrap();
    let tracked = json!({"remote": elsewhere});
    std::fs::write(a.checkout().join(".beadroll.json"), json_line(&tracked)).unwrap();
    let made = a.run(["create", "child", "--parent", &parent, "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let made = parse_json(&made.stdout).unwrap();
    assert_eq!(
        made["unpublished"].as_str(),
        Some("recorded locally, not yet published (CONFIG)"),
        "{made:?}"
    );
}

#[test]
fn init_with_an_import_publishes_the_tracker_at_once() {
    let fresh = crate::sandbox();
    let source = fresh.root().join("issues.jsonl");
    let record = json!({"id": "im-1", "title": "imported", "status": "open", "priority": 2,
                        "issue_type": "task", "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"});
    std::fs::write(&source, json_line(&record) + "\n").unwrap();
    let one = Machine::new(&fresh, "one");
    let made = one
        .bead([
            "init",
            "--prefix",
            "im",
            "--import",
            source.to_str().unwrap(),
        ])
        .unwrap();
    assert_eq!(made["imported"].as_i64(), Some(1));
    assert!(one.bead(["info"]).unwrap().get("unpublished").is_none());
    let two = Machine::new(&fresh, "two");
    two.bead(["sync"]);
    assert_eq!(listed(&two, "id"), ["im-1"]);
    let offline = Machine::new(&fresh, "three");
    let init = offline.run(["init", "--prefix", "im", "--offline", "--json"]);
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
}

#[test]
fn create_with_parent_preserves_publish_warning_alongside_unpublished_count() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let parent = printed_id(a.bead(["create", "parent"]));
    let run = a
        .cmd(["create", "child", "--parent", &parent, "--json"])
        .failpoints("publish.result=error(REMOTE_UNREACHABLE)")
        .run();
    run.assert_ok();
    let made = parse_json(&run.stdout).unwrap();
    assert_eq!(made["unpublished"].as_i64(), Some(2), "{made:?}");
    assert_eq!(
        made["publish_warning"].as_str(),
        Some("recorded locally, not yet published (REMOTE_UNREACHABLE)"),
        "{made:?}"
    );
}

#[test]
fn update_status_closed_and_claimed_reopen_verify_post_exchange_state() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let taken = printed_id(a.bead(["create", "taken over before update close"]));
    let disputed_update = printed_id(a.bead(["create", "concurrent update close"]));
    let disputed_reopen = printed_id(a.bead(["create", "concurrent claimed reopen"]));
    a.bead(["claim", &taken]);
    a.bead(["claim", &disputed_reopen]);
    b.bead(["sync"]);

    // Peer takes over `taken`; original owner runs `update --status closed`.
    b.bead(["takeover", &taken, "-r", "peer took over"]);
    let superseded_run = a
        .cmd(["update", &taken, "--status", "closed", "--json"])
        .run();
    superseded_run.assert_ok();
    let superseded = parse_json(&superseded_run.stdout).unwrap();
    assert_eq!(
        superseded[0]["status"].as_str(),
        Some("in_progress"),
        "superseded update --status closed must report post-sync status: {superseded:?}"
    );
    assert!(
        superseded[0]["superseded"]
            .as_str()
            .is_some_and(|s| s.contains("another owner took over")),
        "superseded update --status closed must report superseded: {superseded:?}"
    );

    // Concurrent remote status change on an unclaimed issue closed via `update --status closed`.
    b.bead(["update", &disputed_update, "--status", "blocked"]);
    let update_human = a
        .cmd(["update", &disputed_update, "--status", "closed"])
        .run();
    update_human.assert_ok();
    assert!(
        update_human
            .stdout
            .contains("status has a concurrent conflict"),
        "update --status closed must warn on post-exchange status conflict: {}",
        update_human.stdout
    );

    // Concurrent remote forced status change while owner reopens a claimed issue.
    b.bead(["update", &disputed_reopen, "--status", "blocked", "--force"]);
    let reopen_human = a.cmd(["reopen", &disputed_reopen]).run();
    reopen_human.assert_ok();
    assert!(
        reopen_human
            .stdout
            .contains("status has a concurrent conflict"),
        "claimed reopen must warn on post-exchange status conflict: {}",
        reopen_human.stdout
    );
}

#[test]
fn sync_after_remote_move_adopts_workspace_and_finalizes_against_it() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let _published = printed_id(a.bead(["create", "published"]));
    b.bead(["sync"]);

    let moved = sandbox.root().join("moved-sync.git");
    git(
        [
            "clone",
            "--mirror",
            sandbox.origin().to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        None,
    );
    let local_id = printed_id(b.bead(["create", "offline before move", "--offline"]));
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );
    let synced_run = b.cmd(["sync", "--json"]).run();
    synced_run.assert_ok();
    let synced = parse_json(&synced_run.stdout).unwrap();
    assert_eq!(synced["pushed"].as_i64(), Some(1), "{synced:?}");
    assert!(
        synced.get("unpublished").is_none(),
        "sync must finalize unpublished count on adopted workspace: {synced:?}"
    );
    assert!(
        b.bead(["info"]).unwrap().get("unpublished").is_none(),
        "adopted workspace must have zero unpublished events"
    );
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(a.checkout()),
    );
    a.bead(["sync"]);
    assert_eq!(
        a.show(&local_id)["title"].as_str(),
        Some("offline before move")
    );
}

#[test]
fn create_parent_silent_returns_post_collision_key_after_sibling_sync_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let parent = printed_id(a.bead(["create", "Shared parent"]));
    b.bead(["sync"]);

    let b_child = printed_id(b.bead(["create", "Child from B", "--parent", &parent]));
    assert_eq!(b_child, format!("{parent}.1"));

    let gate = Gate::new(&sandbox, "create-parent-sibling-merge");
    let failpoint = format!(
        "fetch.fetched@nth(1)={};publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        gate.action()
    );
    let (created, met) = beside(
        || {
            a.cmd(["create", "Child from A", "--parent", &parent, "--silent"])
                .failpoints(&failpoint)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                let pulled = a
                    .cmd(["sync", "--json"])
                    .failpoints(
                        "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
                    )
                    .run();
                assert_eq!(pulled.returncode(), 1, "{}", pulled.stdout);
            })
        },
    );
    assert!(met.is_some(), "create never reached fetch.fetched gate");
    created.assert_ok();
    let returned_key = created.stdout.lines().next().unwrap_or_default().trim();
    assert_eq!(
        returned_key,
        format!("{parent}.2"),
        "create --parent --silent must return post-collision key after sibling merge and unexchanged push: {}",
        created.stdout
    );
    assert_eq!(a.show(returned_key)["title"].as_str(), Some("Child from A"));
}
