use beadroll_test_support::{Machine, code, json};

fn rejected(machine: &Machine, args: &[&str], syntax: &str) {
    let human = machine.run(args);
    assert_eq!(human.returncode(), 1, "{args:?}: {human:?}");
    assert!(human.stdout.is_empty(), "{args:?}: {human:?}");
    assert!(human.stderr.contains(syntax), "{args:?}: {human:?}");

    let json = machine.run(args.iter().copied().chain(["--json"]));
    assert_eq!(json.returncode(), 1, "{args:?}: {json:?}");
    assert!(json.stdout.is_empty(), "{args:?}: {json:?}");
    assert_eq!(code(&json), "VALIDATION", "{args:?}");
    assert!(json.stderr.contains(syntax), "{args:?}: {json:?}");
}

#[test]
fn comments_require_add_for_text_and_writing_options() {
    let sandbox = crate::sandbox();
    let machine = crate::rust_only(&sandbox, "comments");
    machine.bead(["init", "--prefix", "ex"]);
    let issue = machine.bead(["create", "Notes"]).unwrap();
    let key = issue["id"].as_str().unwrap();
    let before = machine.bead(["log", "--limit", "0"]).unwrap();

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
    assert_eq!(machine.bead(["log", "--limit", "0"]).unwrap(), before);
    assert!(
        machine
            .bead(["comments", key])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn dependency_reads_reject_surplus_issues_and_writing_options() {
    let sandbox = crate::sandbox();
    let machine = crate::rust_only(&sandbox, "dependencies");
    machine.bead(["init", "--prefix", "ex"]);
    let a = machine.bead(["create", "A"]).unwrap();
    let b = machine.bead(["create", "B"]).unwrap();
    let a = a["id"].as_str().unwrap();
    let b = b["id"].as_str().unwrap();
    let before = machine.bead(["log", "--limit", "0"]).unwrap();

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
    assert_eq!(machine.bead(["log", "--limit", "0"]).unwrap(), before);
    assert!(
        machine.bead(["dep", a]).unwrap()["dependencies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn comment_reads_and_explicit_add_keep_their_meaning() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "comments");
    machine.bead(["init", "--prefix", "ex"]);
    let issue = machine.bead(["create", "Notes"]).unwrap();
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
        let comments = machine.bead(args).unwrap();
        let comments = comments.as_array().unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0]["text"].as_str(), Some("a note"));
        assert_eq!(comments[1]["text"].as_str(), Some("another note"));
        assert_eq!(comments[1]["author"].as_str(), Some("writer"));
    }
}

#[test]
fn dependency_reads_and_explicit_changes_keep_their_meaning() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "dependencies");
    machine.bead(["init", "--prefix", "ex"]);
    let a = machine.bead(["create", "A"]).unwrap();
    let b = machine.bead(["create", "B"]).unwrap();
    let a = a["id"].as_str().unwrap();
    let b = b["id"].as_str().unwrap();
    machine.bead(["dep", "add", a, b, "--type", "blocks"]);
    for args in [vec!["dep", a], vec!["dep", "list", a]] {
        let listed = machine.bead(args).unwrap();
        let deps = listed["dependencies"].as_array().unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0]["id"].as_str(), Some(b));
        assert_eq!(deps[0]["dependency_type"].as_str(), Some("blocks"));
    }
    let tree = machine.bead(["dep", "tree", a]).unwrap();
    let tree = tree["tree"].as_array().unwrap();
    assert_eq!(tree.len(), 2);
    assert!(tree[0].as_str().unwrap().contains(a));
    assert!(tree[1].as_str().unwrap().contains(b));
    assert_eq!(
        machine.bead(["dep", "cycles"]).unwrap()["count"].as_i64(),
        Some(0)
    );
    machine.bead(["dep", "remove", a, b, "--type", "blocks"]);
    assert!(
        machine.bead(["dep", a]).unwrap()["dependencies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_comment_given_two_ways_is_refused() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "x"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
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
        let refused = machine.run(args.iter().copied().chain(["--json"]));
        assert_eq!(code(&refused), "USAGE", "{args:?}: {}", refused.stderr);
    }
    let shown = machine
        .bead(["comments", key.as_str()])
        .expect("the comments");
    assert_eq!(
        shown,
        beadroll_test_support::Json::Array(Vec::new()),
        "a refused comment was written"
    );
}

#[test]
fn empty_titles_tombstone_creates_and_empty_labels_change_nothing() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "kept"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = |m: &Machine| m.bead(["info"]).unwrap()["events"].clone();
    let before = events(&machine);
    for title in ["", "   "] {
        let refused = machine.run(["update", key.as_str(), "--title", title, "--json"]);
        assert_eq!(
            code(&refused),
            "VALIDATION",
            "{title:?}: {}",
            refused.stderr
        );
        let created = machine.run(["create", title, "--json"]);
        assert_eq!(
            code(&created),
            "VALIDATION",
            "create {title:?}: {}",
            created.stderr
        );
    }
    let shown = machine.bead(["show", key.as_str()]).unwrap();
    assert_eq!(shown[0]["title"].as_str(), Some("kept"), "{shown:?}");
    let tombstone = machine.run(["create", "gone", "-s", "tombstone", "--json"]);
    assert_eq!(code(&tombstone), "VALIDATION", "{}", tombstone.stderr);
    for label in ["", ","] {
        let unchanged = machine.run(["update", key.as_str(), "--add-label", label]);
        assert_eq!(unchanged.returncode(), 0, "{}", unchanged.stderr);
        assert!(
            unchanged.stdout.contains("Unchanged"),
            "{label:?}: {}",
            unchanged.stdout
        );
    }
    assert_eq!(
        events(&machine),
        before,
        "a refused or empty update wrote an event"
    );
}

#[test]
fn removing_a_label_the_issue_does_not_have_writes_nothing() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "x", "-l", "kept"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = |m: &Machine| m.bead(["info"]).unwrap()["events"].clone();
    let before = events(&machine);
    let updated = machine.run(["update", key.as_str(), "--remove-label", "nosuch"]);
    assert_eq!(updated.returncode(), 0, "{}", updated.stderr);
    assert_eq!(events(&machine), before, "a removal of nothing was written");
    machine.bead(["update", key.as_str(), "--remove-label", "kept"]);
    let shown = machine.bead(["show", key.as_str()]).unwrap();
    assert!(
        shown[0].get("labels").is_none_or(|l| l == &json!([])),
        "{shown:?}"
    );
}

#[test]
fn missing_arguments_say_what_is_missing_and_how_to_give_it() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let claim = machine.run(["claim", "--json"]);
    assert_eq!(code(&claim), "USAGE", "{}", claim.stderr);
    assert!(
        claim.stderr.contains("not provided: <ID>"),
        "{}",
        claim.stderr
    );
    let add = machine.run(["comments", "add", "--json"]);
    assert_eq!(code(&add), "VALIDATION", "{}", add.stderr);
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
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "x"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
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
    let refused = machine.run(["update", key.as_str(), "--parent", "", "--json"]);
    assert!(
        refused.stderr.contains("bead dep remove"),
        "{}",
        refused.stderr
    );
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    assert_eq!(
        listed["total"],
        json!(1),
        "a refused create made an issue: {listed:?}"
    );
}

#[test]
fn update_refuses_what_it_would_undo_itself() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "x"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = || machine.bead(["info"]).unwrap()["events"].clone();
    let before = events();
    let claimed = machine.run([
        "update",
        key.as_str(),
        "--claim",
        "--status",
        "open",
        "--title",
        "y",
        "--json",
    ]);
    assert_eq!(code(&claimed), "VALIDATION", "{}", claimed.stderr);
    let labels = machine.run([
        "update",
        key.as_str(),
        "--set-labels",
        "a,b",
        "--add-label",
        "c",
        "--json",
    ]);
    assert_eq!(code(&labels), "USAGE", "{}", labels.stderr);
    let removed = machine.run([
        "update",
        key.as_str(),
        "--set-labels",
        "a",
        "--remove-label",
        "a",
        "--json",
    ]);
    assert_eq!(code(&removed), "USAGE", "{}", removed.stderr);
    assert_eq!(events(), before, "a refused update wrote");
}

#[test]
fn an_option_given_as_nothing_is_refused() {
    let sandbox = crate::sandbox();
    let fresh = Machine::new(&sandbox, "fresh");
    for args in [&["init", "--prefix", ""][..], &["init", "--remote", ""]] {
        let run = fresh.run(args.iter().copied().chain(["--json"]));
        assert_eq!(code(&run), "VALIDATION", "{args:?}: {}", run.stderr);
    }
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let key = machine.bead(["create", "x"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let events = || machine.bead(["info"]).unwrap()["events"].clone();
    let before = events();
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
        let run = machine.run(args.iter().copied().chain(["--json"]));
        assert_eq!(code(&run), expected, "{args:?}: {}", run.stderr);
    }
    assert_eq!(events(), before, "a refused option wrote");
}

#[test]
fn an_unknown_status_to_set_is_refused_with_those_the_command_takes() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a");
    machine.bead(["init", "--prefix", "ex"]);
    let created = machine.bead(["create", "x"]).unwrap();
    let key = created["id"].as_str().unwrap();
    let events = || machine.bead(["info"]).unwrap()["events"].clone();
    let before = events();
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
        rejected(&machine, args, &message);
        let human = machine.run(args);
        assert_eq!(human.stderr.trim_end(), format!("Error: {message}"));
    }
    assert_eq!(events(), before, "a refused status wrote");
}
