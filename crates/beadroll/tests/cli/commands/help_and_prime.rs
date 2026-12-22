mod standing;
mod sync;

use std::path::Path;

use beadroll_test_support::{Machine, Sandbox, git, json_find, parse_json};

fn set_up() -> (Sandbox, Machine) {
    crate::fresh_machine("help-a")
}

#[test]
fn no_arguments_and_help_print_the_overview_and_exit_zero() {
    let (_sandbox, a) = set_up();
    for argv in [&[][..], &["--help"], &["-h"], &["help"]] {
        let result = a.run(argv);
        assert_eq!(result.returncode(), 0, "{argv:?}: {}", result.stderr);
        for section in ["Find work", "Do work", "Coordinate", "Agents", "--json"] {
            assert!(
                result.stdout.contains(section),
                "{argv:?}: no {section:?} in {}",
                result.stdout
            );
        }
        assert!(!result.crashed(), "{argv:?}: {}", result.stderr);
    }
    let overview = a.run(["--json"]).assert_json();
    assert!(overview.get("help").is_some(), "{overview:?}");
}

#[test]
fn help_command_shows_one_commands_usage() {
    let (_sandbox, a) = set_up();
    let result = a.run(["help", "claim"]);
    result.assert_ok();
    assert!(
        result.stdout.contains("Usage: bead claim"),
        "{}",
        result.stdout
    );
    assert!(result.stdout.contains("--offline"), "{}", result.stdout);
    assert!(!result.stdout.contains("\\x0a"), "{}", result.stdout);
    assert!(a.run(["prime"]).stdout.contains("\n1. Find work"));
    a.run_json(["help", "nonsense"]).assert_error_code("USAGE");
}

#[test]
fn help_reaches_a_commands_word_forms_and_the_board_from_either_side() {
    let (_sandbox, a) = set_up();
    let dep = ["add", "remove", "rm", "list", "tree", "cycles"].map(|form| ("dep", form));
    let comments = ["add", "list"].map(|form| ("comments", form));
    for (command, form) in dep.into_iter().chain(comments) {
        let page = a.run([command, form, "--help"]);
        page.assert_ok();
        let helped = a.run(["help", command, form]);
        helped.assert_ok();
        assert_eq!(helped.stdout, page.stdout, "help {command} {form}");
    }
    for (asked, page) in [
        (
            &["board", "help", "post"][..],
            &["board", "post", "--help"][..],
        ),
        (&["board", "help"], &["board", "--help"]),
    ] {
        let helped = a.run(asked);
        helped.assert_ok();
        assert_eq!(helped.stdout, a.run(page).stdout, "{asked:?}");
    }
    for unknown in [
        &["board", "help", "nonsense"][..],
        &["help", "dep", "nonsense"],
    ] {
        a.run_json(unknown).assert_error_code("USAGE");
    }
}

#[test]
fn a_misspelled_command_suggests_the_nearest_command() {
    let (_sandbox, a) = set_up();
    let refused = a.run_json(["lisst"]);
    refused.assert_error_code("USAGE");
    let error = parse_json(&refused.stderr).unwrap();
    let message = error["error"]["message"].as_str().expect("a message");
    assert!(message.contains("'list'"), "{message}");
}

#[test]
fn a_word_other_trackers_use_suggests_what_bead_calls_it() {
    let (_sandbox, a) = set_up();
    for (tried, meant) in [
        (&["comment", "ex-1", "text"][..], "'comments add'"),
        (&["done", "ex-1"], "'close'"),
        (&["new", "title"], "'create'"),
        (&["create", "title", "--desc", "text"], "'--description'"),
        (&["close", "ex-1", "-m", "why"], "'--reason'"),
        (&["list", "-n", "3"], "'--limit'"),
    ] {
        let refused = a.run(tried);
        refused.assert_exit(2);
        assert!(
            refused
                .stderr
                .contains(&format!("exists: {meant}\n\nUsage: bead ")),
            "{tried:?}: {}",
            refused.stderr
        );
    }
    let elsewhere = a.run(["comments", "ex-1", "--body", "text"]);
    assert!(
        !elsewhere.stderr.contains("--description"),
        "{}",
        elsewhere.stderr
    );
}

#[test]
fn prime_names_every_error_code() {
    let (_sandbox, a) = set_up();
    let primed = a.run(["prime"]);
    primed.assert_ok();
    let words: std::collections::BTreeSet<&str> = (primed.stdout)
        .split(|c: char| !(c.is_ascii_uppercase() || c == '_'))
        .collect();
    let missing: Vec<&str> = (beadroll_core::code::Code::ALL.iter())
        .map(|code| code.as_str())
        .filter(|code| !words.contains(code))
        .collect();
    assert_eq!(missing, Vec::<&str>::new(), "prime does not name these");
}

#[test]
fn prime_and_onboard_work_with_and_without_a_tracker() {
    let (sandbox, a) = set_up();
    let outside = a.cmd(["prime"]).cwd(sandbox.root()).run();
    outside.assert_ok();
    assert!(
        outside.stdout.contains("Not inside a git repository"),
        "{}",
        outside.stdout
    );
    let before = a.run(["prime"]);
    before.assert_ok();
    assert!(
        before.stdout.contains("No tracker here yet"),
        "{}",
        before.stdout
    );
    let onboard = a.run(["onboard"]);
    onboard.assert_ok();
    assert!(!onboard.stdout.trim().is_empty(), "onboard printed nothing");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.expect_json(["create", "primed"]);
    let key = created["id"].as_str().unwrap();
    a.bead(["claim", key, "--offline"]);
    let primed = a.expect_json(["prime"]);
    let prime = primed["prime"].as_str().unwrap();
    let actor = primed["actor"].as_str().unwrap();
    for wanted in ["bead claim ID", "ALREADY_CLAIMED", "Tracker 'ex'", actor] {
        assert!(prime.contains(wanted), "no {wanted:?} in {prime}");
    }
    assert!(actor.contains("help-a-thread-0001"), "{actor}");
    let onboard = a.run(["onboard"]);
    onboard.assert_ok();
    assert!(onboard.stdout.contains("bead prime"), "{}", onboard.stdout);
    assert!(onboard.stdout.contains("bead ready"), "{}", onboard.stdout);
    let agents = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../AGENTS.md");
    let agents = std::fs::read_to_string(agents).unwrap();
    assert!(
        agents.contains(onboard.stdout.trim()),
        "AGENTS.md's work-tracking block must be bead onboard's output"
    );
}

#[test]
fn help_needs_no_repository_and_creates_no_state() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("help-outside-a-repository");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");
    for args in [&["--help"][..], &["create", "--help"]] {
        let result = sandbox.cmd(args).cwd(&root).env("BEAD_HOME", &state).run();
        assert_eq!(result.returncode(), 0, "{args:?}: {}", result.stderr);
        assert!(
            result.stdout.to_lowercase().contains("usage:"),
            "{args:?}: {}",
            result.stdout
        );
        assert!(!state.exists(), "{args:?} created {}", state.display());
    }
}

#[test]
fn prime_says_what_is_held_provisionally_and_not_yet_published() {
    let (_sandbox, a) = crate::tracker("a");
    let key = a.create("x");
    a.bead(["claim", key.as_str(), "--offline"]);
    let primed = a.run(["prime"]);
    primed.assert_ok();
    let text = primed.stdout.replace('\n', " ");
    assert!(
        text.contains("provisionally by you") && text.contains(&key),
        "{text}"
    );
    assert!(
        text.contains("1 event not yet published: bead sync"),
        "{text}"
    );
    a.sync();
    let primed = a.run(["prime"]);
    assert!(
        !primed.stdout.contains("published: bead sync"),
        "{}",
        primed.stdout
    );
}

#[test]
fn prime_counts_batch_pending_attempt_once() {
    let (_sandbox, m) = crate::this_build_tracker("batch");
    let p1 = m.create("Pending one");
    let p2 = m.create("Pending two");
    m.expect_json(["sync"]);

    crate::fixtures::crash_before_push(m.cmd(["claim", &p1, &p2, "--json"]));

    let prime = m.expect_json(["prime"]);
    assert_eq!(
        prime["anomalies"]["waiting_attempts"].as_i64(),
        Some(1),
        "one multi-issue pending attempt file must count as 1 waiting attempt: {prime:?}"
    );
    let prime_human = m.cmd(["prime"]).run();
    prime_human.assert_ok();
    assert!(
        prime_human
            .stdout
            .contains("1 attempt(s) of this machine awaiting the remote"),
        "prime summary text must match anomalies.waiting_attempts: {}",
        prime_human.stdout
    );
}

#[test]
fn prime_active_peers_tracks_last_activity_per_owner() {
    let (_sandbox, a) = crate::this_build_tracker("a");
    let i1 = a.create("Alice task");
    let i2 = a.create("Bob task");

    let alice_claim = a.expect_json(["claim", &i1, "--actor", "alice"]);
    let alice_since = alice_claim[0]["claim"]["since"]
        .as_str()
        .unwrap()
        .to_owned();
    let bob_claim = a
        .cmd(["claim", &i2, "--actor", "bob"])
        .failpoints("clock=offset(120s)")
        .run_json();
    bob_claim.assert_ok();
    let bob_comment = a
        .cmd(["comments", "add", &i2, "bob working", "--actor", "bob"])
        .failpoints("clock=offset(180s)")
        .run_json();
    bob_comment.assert_ok();

    let prime = a.expect_json(["prime", "--actor", "observer"]);
    let peers = &prime["active_peers"];
    let alice = json_find(peers, "owner", "alice");
    let bob = json_find(peers, "owner", "bob");
    assert!(
        bob["last_activity"].as_str() > alice["last_activity"].as_str(),
        "bob's later comment must advance bob's last_activity beyond alice: {peers:?}"
    );
    assert_eq!(
        alice["last_activity"].as_str(),
        Some(alice_since.as_str()),
        "bob's activity on the same machine/thread must not update alice's last_activity: {peers:?}"
    );
}

#[test]
fn prime_guides_unresolved_separately_from_retryable() {
    let (_sandbox, m) = crate::tracker("guide");
    let prime_out = m.cmd(["prime"]).run();
    prime_out.assert_ok();
    let retryable_line = prime_out
        .stdout
        .lines()
        .find(|line| line.contains("Retryable"))
        .expect("prime prints Retryable row");
    assert!(
        !retryable_line.contains("UNRESOLVED"),
        "UNRESOLVED must not be grouped as unconditionally Retryable: {retryable_line}"
    );
    assert!(
        prime_out
            .stdout
            .contains("UNRESOLVED: check retryable and hint"),
        "prime must direct readers to check retryable and hint for UNRESOLVED: {}",
        prime_out.stdout
    );
}

#[test]
fn prime_reports_unborn_git_branch_before_first_commit() {
    let sandbox = crate::sandbox();
    let unborn_dir = sandbox.root().join("unborn-repo");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    git(["init", "-b", "feat/unborn"], Some(&unborn_dir));
    let unborn_home = sandbox.root().join("unborn-home");

    let init_out = sandbox
        .cmd(["init", "--prefix", "ub", "--offline"])
        .cwd(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .run_json();
    init_out.assert_ok();

    let prime = sandbox
        .cmd(["prime"])
        .cwd(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .expect_json();
    assert_eq!(
        prime["current_branch"].as_str(),
        Some("feat/unborn"),
        "unborn git branch must be reported before first commit: {prime:?}"
    );
}

#[test]
fn bare_board_prints_help_outside_repo_and_creates_no_state() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-outside");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");

    for argv in [&["board"][..], &["board", "--help"], &["help", "board"]] {
        let result = sandbox.cmd(argv).cwd(&root).env("BEAD_HOME", &state).run();
        assert_eq!(result.returncode(), 0, "{argv:?}: {}", result.stderr);
        assert!(
            result.stdout.contains("Usage: bead board"),
            "{argv:?}: {}",
            result.stdout
        );
        assert!(!state.exists(), "{argv:?} created {}", state.display());
    }

    let json_help = sandbox
        .cmd(["board", "--json"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .expect_json();
    assert!(
        json_help["help"]
            .as_str()
            .is_some_and(|text| text.contains("Usage: bead board")),
        "{json_help:?}"
    );
    assert!(!state.exists(), "board --json created {}", state.display());

    let board_schema = sandbox
        .cmd(["schema", "board"])
        .cwd(&root)
        .env("BEAD_HOME", &state)
        .expect_json();
    assert_eq!(
        board_schema["commands"][0]["name"].as_str(),
        Some("board"),
        "{board_schema:?}"
    );
    assert_eq!(
        board_schema["commands"][0]["scope"].as_str(),
        Some("board"),
        "{board_schema:?}"
    );
}
