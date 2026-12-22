use beadroll_test_support::{Machine, code, json};

use crate::commands::fixtures::{event_count, validation_errors};

fn rejected(machine: &Machine, args: &[&str], syntax: &str) -> String {
    let (human, json) = validation_errors(machine, args);
    assert!(human.stderr.contains(syntax), "{args:?}: {human:?}");
    assert!(json.stderr.contains(syntax), "{args:?}: {json:?}");
    human.stderr
}

#[test]
fn comments_require_add_for_text_and_writing_options() {
    let (_sandbox, machine) = crate::this_build_tracker("comments");
    let issue = machine.expect_json(["create", "Notes"]);
    let key = issue["id"].as_str().unwrap();
    let before = machine.expect_json(["log", "--limit", "0"]);

    for form in [vec!["comments", key], vec!["comments", "list", key]] {
        for extra in [
            vec!["a note"],
            vec!["several", "words"],
            vec![""],
            vec!["-m", "a note"],
            vec!["--message", ""],
            vec!["-f", "missing-comment-file"],
            vec!["--file", "-"],
            vec!["--author", "someone"],
        ] {
            let args: Vec<_> = form.iter().copied().chain(extra).collect();
            rejected(&machine, &args, "bead comments add ISSUE TEXT");
        }
    }
    for args in [
        vec!["comments"],
        vec!["comments", "list"],
        vec!["comments", "add"],
    ] {
        rejected(&machine, &args, "bead comments add ISSUE TEXT");
    }
    assert_eq!(machine.expect_json(["log", "--limit", "0"]), before);
    assert!(
        machine
            .expect_json(["comments", key])
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn dependency_reads_reject_surplus_issues_and_writing_options() {
    let (_sandbox, machine) = crate::this_build_tracker("dependencies");
    let (a, b) = (machine.create("A"), machine.create("B"));
    let (a, b) = (a.as_str(), b.as_str());
    let before = machine.expect_json(["log", "--limit", "0"]);

    for form in [vec!["dep", a], vec!["dep", "list", a]] {
        for extra in [vec![b], vec![""], vec!["--type", "blocks"]] {
            let args: Vec<_> = form.iter().copied().chain(extra).collect();
            rejected(&machine, &args, "bead dep add ISSUE DEPENDS_ON");
        }
    }
    rejected(&machine, &["dep", "tree", a, b], "bead dep tree ISSUE");
    rejected(&machine, &["dep", "cycles", a], "bead dep cycles");
    for form in [vec!["dep", "tree", a], vec!["dep", "cycles"]] {
        let args: Vec<_> = form.into_iter().chain(["--type", "blocks"]).collect();
        rejected(&machine, &args, "bead dep add ISSUE DEPENDS_ON");
    }
    assert_eq!(machine.expect_json(["log", "--limit", "0"]), before);
    assert!(
        machine.expect_json(["dep", a])["dependencies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn comment_reads_and_explicit_add_keep_their_meaning() {
    let (_sandbox, machine) = crate::tracker("comments");
    let issue = machine.expect_json(["create", "Notes"]);
    let key = issue["id"].as_str().unwrap();
    for args in [vec!["comments", key], vec!["comments", "list", key]] {
        let run = machine.run(args);
        assert_eq!(run.returncode(), 0, "{run:?}");
        assert_eq!(run.stdout.trim(), "No comments");
    }
    machine.bead(["comments", "add", key, "a", "note"]);
    machine.bead([
        "comments",
        "add",
        key,
        "-m",
        "another note",
        "--author",
        "writer",
    ]);
    for args in [vec!["comments", key], vec!["comments", "list", key]] {
        let comments = machine.expect_json(args);
        let comments = comments.as_array().unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0]["text"].as_str(), Some("a note"));
        assert_eq!(comments[1]["text"].as_str(), Some("another note"));
        assert_eq!(comments[1]["author"].as_str(), Some("writer"));
    }
}

#[test]
fn dependency_reads_and_explicit_changes_keep_their_meaning() {
    let (_sandbox, machine) = crate::tracker("dependencies");
    let (a, b) = (machine.create("A"), machine.create("B"));
    let (a, b) = (a.as_str(), b.as_str());
    machine.bead(["dep", "add", a, b, "--type", "blocks"]);
    for args in [vec!["dep", a], vec!["dep", "list", a]] {
        let listed = machine.expect_json(args);
        let deps = listed["dependencies"].as_array().unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0]["id"].as_str(), Some(b));
        assert_eq!(deps[0]["dependency_type"].as_str(), Some("blocks"));
    }
    let tree = machine.expect_json(["dep", "tree", a]);
    let tree = tree["tree"].as_array().unwrap();
    assert_eq!(tree.len(), 2);
    assert!(tree[0].as_str().unwrap().contains(a));
    assert!(tree[1].as_str().unwrap().contains(b));
    assert_eq!(
        machine.expect_json(["dep", "cycles"])["count"].as_i64(),
        Some(0)
    );
    machine.bead(["dep", "remove", a, b, "--type", "blocks"]);
    assert!(
        machine.expect_json(["dep", a])["dependencies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_comment_given_two_ways_is_refused() {
    let (sandbox, machine) = crate::tracker("a");
    let key = machine.create("x");
    let file = sandbox.root().join("comment.txt");
    std::fs::write(&file, "from the file").unwrap();
    let file = file.to_str().unwrap();
    for args in [
        &[
            "comments",
            "add",
            key.as_str(),
            "first",
            "words",
            "-m",
            "second",
        ][..],
        &["comments", "add", key.as_str(), "-m", "second", "-f", file],
    ] {
        let refused = machine.run_json(args);
        assert_eq!(code(&refused), "USAGE", "{args:?}: {}", refused.stderr);
    }
    let shown = machine.expect_json(["comments", key.as_str()]);
    assert_eq!(
        shown,
        beadroll_test_support::Json::Array(Vec::new()),
        "a refused comment was written"
    );
}

#[test]
fn empty_titles_tombstone_creates_and_empty_labels_change_nothing() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.create("kept");
    let before = event_count(&machine);
    for title in ["", "   "] {
        let refused = machine.run_json(["update", key.as_str(), "--title", title]);
        assert_eq!(
            code(&refused),
            "VALIDATION",
            "{title:?}: {}",
            refused.stderr
        );
        let created = machine.run_json(["create", title]);
        assert_eq!(
            code(&created),
            "VALIDATION",
            "create {title:?}: {}",
            created.stderr
        );
    }
    let shown = machine.expect_json(["show", key.as_str()]);
    assert_eq!(shown[0]["title"].as_str(), Some("kept"), "{shown:?}");
    let tombstone = machine.run_json(["create", "gone", "-s", "tombstone"]);
    tombstone.assert_error_code("VALIDATION");
    for label in ["", ","] {
        let unchanged = machine.run(["update", key.as_str(), "--add-label", label]);
        unchanged.assert_ok();
        assert!(
            unchanged.stdout.contains("Unchanged"),
            "{label:?}: {}",
            unchanged.stdout
        );
    }
    assert_eq!(
        event_count(&machine),
        before,
        "a refused or empty update wrote an event"
    );
}

#[test]
fn update_label_adds_to_the_labels_as_create_label_does() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.create_with("labelled", &["--label", "one,two"]);
    machine.bead(["update", key.as_str(), "--label", "three"]);
    machine.bead([
        "update",
        key.as_str(),
        "--label",
        "four",
        "--add-label",
        "five",
    ]);
    assert_eq!(
        machine.show(&key)["labels"],
        beadroll_test_support::json!(["five", "four", "one", "three", "two"])
    );
}

#[test]
fn removing_a_label_the_issue_does_not_have_writes_nothing() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.expect_json(["create", "x", "-l", "kept"])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = event_count(&machine);
    let updated = machine.run(["update", key.as_str(), "--remove-label", "nosuch"]);
    updated.assert_ok();
    assert_eq!(
        event_count(&machine),
        before,
        "a removal of nothing was written"
    );
    machine.bead(["update", key.as_str(), "--remove-label", "kept"]);
    let shown = machine.expect_json(["show", key.as_str()]);
    assert!(
        shown[0].get("labels").is_none_or(|l| l == &json!([])),
        "{shown:?}"
    );
}

#[test]
fn missing_arguments_say_what_is_missing_and_how_to_give_it() {
    let (_sandbox, machine) = crate::tracker("a");
    let claim = machine.run_json(["claim"]);
    claim.assert_error_code("USAGE");
    assert!(
        claim.stderr.contains("not provided: <ID>"),
        "{}",
        claim.stderr
    );
    let add = machine.run_json(["comments", "add"]);
    add.assert_error_code("VALIDATION");
    assert!(
        add.stderr.contains("usage: bead comments add ISSUE TEXT"),
        "{}",
        add.stderr
    );
    assert!(
        !add.stderr.contains("to add a comment, use"),
        "{}",
        add.stderr
    );
}

#[test]
fn an_empty_parent_or_type_is_refused() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.create("x");
    for args in [
        &["update", key.as_str(), "--parent", ""][..],
        &["update", key.as_str(), "-t", ""],
        &["create", "y", "--type", " "],
        &["create", "y", "--parent", ""],
    ] {
        let mut args = args.to_vec();
        args.push("--json");
        let run = machine.run(&args);
        assert_eq!(code(&run), "VALIDATION", "{args:?}: {}", run.stderr);
    }
    let refused = machine.run_json(["update", key.as_str(), "--parent", ""]);
    assert!(
        refused.stderr.contains("bead dep remove"),
        "{}",
        refused.stderr
    );
    let listed = machine.list_all();
    assert_eq!(
        listed["total"],
        json!(1),
        "a refused create made an issue: {listed:?}"
    );
}

#[test]
fn update_refuses_what_it_would_undo_itself() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.create("x");
    let before = event_count(&machine);
    let claimed = machine.run_json([
        "update",
        key.as_str(),
        "--claim",
        "--status",
        "open",
        "--title",
        "y",
    ]);
    claimed.assert_error_code("VALIDATION");
    let labels = machine.run_json([
        "update",
        key.as_str(),
        "--set-labels",
        "a,b",
        "--add-label",
        "c",
    ]);
    labels.assert_error_code("USAGE");
    let removed = machine.run_json([
        "update",
        key.as_str(),
        "--set-labels",
        "a",
        "--remove-label",
        "a",
    ]);
    removed.assert_error_code("USAGE");
    assert_eq!(event_count(&machine), before, "a refused update wrote");
}

#[test]
fn an_option_given_as_nothing_is_refused() {
    let (sandbox, fresh) = crate::fresh_machine("fresh");
    for args in [&["init", "--prefix", ""][..], &["init", "--remote", ""]] {
        let run = fresh.run_json(args);
        assert_eq!(code(&run), "VALIDATION", "{args:?}: {}", run.stderr);
    }
    let machine = Machine::new(&sandbox, "a").initialized("ex");
    let key = machine.create("x");
    let before = event_count(&machine);
    let refused: [(&[&str], &str); 8] = [
        (&["update", key.as_str(), "--status", ""], "VALIDATION"),
        (&["create", "y", "--status", " "], "VALIDATION"),
        (&["log", ""], "VALIDATION"),
        (&["list", "--assignee", ""], "VALIDATION"),
        (&["ready", "--assignee", ""], "VALIDATION"),
        (
            &["comments", "add", key.as_str(), "hi", "--author", ""],
            "VALIDATION",
        ),
        (&["machines", "--name", ""], "USAGE"),
        (&["export", "-o", ""], "USAGE"),
    ];
    for (args, expected) in refused {
        let run = machine.run_json(args);
        assert_eq!(code(&run), expected, "{args:?}: {}", run.stderr);
    }
    assert_eq!(event_count(&machine), before, "a refused option wrote");
}

#[test]
fn an_unknown_status_to_set_is_refused_with_those_the_command_takes() {
    let (_sandbox, machine) = crate::tracker("a");
    let created = machine.expect_json(["create", "x"]);
    let key = created["id"].as_str().unwrap();
    let before = event_count(&machine);
    let settable = "--status takes open, blocked, deferred or closed";
    let refused: [(&[&str], String); 6] = [
        (
            &["update", key, "--status", "done"],
            format!("unknown status 'done': {settable}, or in_progress to claim the issue"),
        ),
        (
            &["update", key, "-s", "in-progress"],
            format!(
                "unknown status 'in-progress': {settable}, or in_progress to claim the issue; \
                 did you mean in_progress?"
            ),
        ),
        (
            &["update", key, "--claim", "--status", "Closed"],
            format!(
                "unknown status 'Closed': {settable}, or in_progress to claim the issue; \
                 did you mean closed?"
            ),
        ),
        (
            &["create", "y", "-s", "done"],
            format!("unknown status 'done': {settable}"),
        ),
        (
            &["create", "y", "--status", "in-progress"],
            format!("unknown status 'in-progress': {settable}"),
        ),
        (
            &["create", "y", "--status", "block"],
            format!("unknown status 'block': {settable}; did you mean blocked?"),
        ),
    ];
    for (args, message) in refused {
        let error = rejected(&machine, args, &message);
        assert_eq!(error.trim_end(), format!("Error: {message}"));
    }
    assert_eq!(event_count(&machine), before, "a refused status wrote");
}

#[test]
fn a_deleted_issue_takes_no_edit_or_comment_until_it_is_reopened() {
    let (_sandbox, machine) = crate::tracker("a");
    let key = machine.create("gone");
    let live = machine.create("live");
    machine.bead(["delete", key.as_str()]);
    let before = event_count(&machine);
    for args in [
        &["update", live.as_str(), key.as_str(), "--title", "new"][..],
        &["update", key.as_str(), "--status", "closed"],
        &["update", key.as_str(), "--add-label", "late"],
        &["comments", "add", key.as_str(), "late"],
    ] {
        let refused = machine.run_json(args);
        assert_eq!(code(&refused), "VALIDATION", "{args:?}: {}", refused.stderr);
        assert!(
            refused.stderr.contains(&format!("bead reopen {key}")),
            "{args:?}: {}",
            refused.stderr
        );
    }
    assert_eq!(event_count(&machine), before, "a refused edit was written");
    assert_eq!(machine.show(&key)["status"].as_str(), Some("tombstone"));

    machine.bead([
        "update",
        key.as_str(),
        "--status",
        "open",
        "--title",
        "back",
    ]);
    machine.bead(["comments", "add", key.as_str(), "welcome back"]);
    let shown = machine.show(&key);
    assert_eq!(shown["status"].as_str(), Some("open"));
    assert_eq!(shown["title"].as_str(), Some("back"));
}
