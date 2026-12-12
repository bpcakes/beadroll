mod standing;
mod sync;

use std::path::Path;

use beadroll_test_support::{Machine, Sandbox, code, git, parse_json};

use super::fixtures::{create, machine, rust_machine};

fn set_up() -> (Sandbox, Machine) {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "help-a");
    (sandbox, a)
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
    let overview = parse_json(&a.run(["--json"]).stdout).unwrap();
    assert!(overview.get("help").is_some(), "{overview:?}");
}

#[test]
fn help_command_shows_one_commands_usage() {
    let (_sandbox, a) = set_up();
    let result = a.run(["help", "claim"]);
    assert_eq!(result.returncode(), 0, "{}", result.stderr);
    assert!(
        result.stdout.contains("Usage: bead claim"),
        "{}",
        result.stdout
    );
    assert!(result.stdout.contains("--offline"), "{}", result.stdout);
    assert!(!result.stdout.contains("\\x0a"), "{}", result.stdout);
    assert!(a.run(["prime"]).stdout.contains("\n1. Find work"));
    assert_eq!(code(&a.run(["help", "nonsense", "--json"])), "USAGE");
}

const COMMANDS: [&str; 36] = [
    "init",
    "import",
    "export",
    "create",
    "update",
    "claim",
    "release",
    "takeover",
    "claims",
    "close",
    "reopen",
    "delete",
    "show",
    "context",
    "list",
    "ready",
    "blocked",
    "tree",
    "stats",
    "search",
    "dep",
    "comments",
    "conflicts",
    "resolve",
    "lint",
    "sync",
    "diff",
    "log",
    "info",
    "snapshot",
    "machines",
    "recap",
    "help",
    "prime",
    "onboard",
    "schema",
];

#[test]
fn every_command_has_help() {
    let (_sandbox, a) = set_up();
    for name in COMMANDS {
        for argv in [[name, "--help"], ["help", name]] {
            let result = a.run(argv);
            assert_eq!(result.returncode(), 0, "{argv:?}: {}", result.stderr);
            let (stdout, usage) = (&result.stdout, format!("Usage: bead {name}"));
            assert!(stdout.contains(&usage), "{argv:?}: {stdout}");
        }
    }
    let refused = a.run(["lisst", "--json"]);
    assert_eq!(code(&refused), "USAGE", "{}", refused.stderr);
    let error = parse_json(&refused.stderr).unwrap();
    let message = error["error"]["message"].as_str().expect("a message");
    assert!(message.contains("'list'"), "{message}");
}

#[test]
fn prime_names_every_error_code() {
    let (_sandbox, a) = set_up();
    let primed = a.run(["prime"]);
    assert_eq!(primed.returncode(), 0, "{}", primed.stderr);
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
    assert_eq!(outside.returncode(), 0, "{}", outside.stderr);
    assert!(
        outside.stdout.contains("Not inside a git repository"),
        "{}",
        outside.stdout
    );
    let before = a.run(["prime"]);
    assert_eq!(before.returncode(), 0, "{}", before.stderr);
    assert!(
        before.stdout.contains("No tracker here yet"),
        "{}",
        before.stdout
    );
    let onboard = a.run(["onboard"]);
    assert_eq!(onboard.returncode(), 0, "{}", onboard.stderr);
    assert!(!onboard.stdout.trim().is_empty(), "onboard printed nothing");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "primed"]).unwrap();
    let key = created["id"].as_str().unwrap();
    a.bead(["claim", key, "--offline"]);
    let primed = a.bead(["prime"]).unwrap();
    let prime = primed["prime"].as_str().unwrap();
    let actor = primed["actor"].as_str().unwrap();
    for wanted in ["bead claim ID", "ALREADY_CLAIMED", "Tracker 'ex'", actor] {
        assert!(prime.contains(wanted), "no {wanted:?} in {prime}");
    }
    assert!(actor.contains("help-a-thread-0001"), "{actor}");
    let onboard = a.run(["onboard"]);
    assert_eq!(onboard.returncode(), 0, "{}", onboard.stderr);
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
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = a.bead(["create", "x"]).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.bead(["claim", key.as_str(), "--offline"]);
    let primed = a.run(["prime"]);
    assert_eq!(primed.returncode(), 0, "{}", primed.stderr);
    let text = primed.stdout.replace('\n', " ");
    assert!(
        text.contains("provisionally by you") && text.contains(&key),
        "{text}"
    );
    assert!(
        text.contains("1 event not yet published: bead sync"),
        "{text}"
    );
    a.bead(["sync"]);
    let primed = a.run(["prime"]);
    assert!(
        !primed.stdout.contains("published: bead sync"),
        "{}",
        primed.stdout
    );
}

#[test]
fn prime_counts_batch_pending_attempt_once() {
    let sandbox = crate::sandbox();
    let m = rust_machine(&sandbox, "batch");
    let p1 = create(&m, &["Pending one"]);
    let p2 = create(&m, &["Pending two"]);
    m.bead(["sync"]).unwrap();

    let stopped = m
        .cmd(["claim", &p1, &p2, "--json"])
        .failpoints("ownership.before-publish=exit(98)")
        .run();
    assert_eq!(stopped.returncode(), 98, "{}", stopped.stderr);

    let prime = m.bead(["prime"]).unwrap();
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
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let i1 = create(&a, &["Alice task"]);
    let i2 = create(&a, &["Bob task"]);

    let alice_claim = a.bead(["claim", &i1, "--actor", "alice"]).unwrap();
    let alice_since = alice_claim[0]["claim"]["since"]
        .as_str()
        .unwrap()
        .to_owned();
    let bob_claim = a
        .cmd(["claim", &i2, "--actor", "bob", "--json"])
        .failpoints("clock=offset(120s)")
        .run();
    bob_claim.assert_ok();
    let bob_comment = a
        .cmd([
            "comments",
            "add",
            &i2,
            "bob working",
            "--actor",
            "bob",
            "--json",
        ])
        .failpoints("clock=offset(180s)")
        .run();
    bob_comment.assert_ok();

    let prime = a.bead(["prime", "--actor", "observer"]).unwrap();
    let peers = prime["active_peers"].as_array().unwrap();
    let alice = peers
        .iter()
        .find(|p| p["owner"].as_str() == Some("alice"))
        .expect("alice listed in active_peers");
    let bob = peers
        .iter()
        .find(|p| p["owner"].as_str() == Some("bob"))
        .expect("bob listed in active_peers");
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
    let sandbox = crate::sandbox();
    let m = machine(&sandbox, "guide");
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
        .cmd(["init", "--prefix", "ub", "--offline", "--json"])
        .cwd(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .run();
    init_out.assert_ok();

    let prime_out = sandbox
        .cmd(["prime", "--json"])
        .cwd(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .run();
    prime_out.assert_ok();
    let prime = parse_json(&prime_out.stdout).unwrap();
    assert_eq!(
        prime["current_branch"].as_str(),
        Some("feat/unborn"),
        "unborn git branch must be reported before first commit: {prime:?}"
    );
}
