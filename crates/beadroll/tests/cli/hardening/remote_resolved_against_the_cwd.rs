use std::path::Path;

use beadroll_test_support::{Json, Machine, code, git, json, json_line, parse_json, printed_id};

fn nested_repository(path: &Path) {
    git(
        [
            "init",
            "-q",
            "-b",
            "main",
            path.to_str().expect("a UTF-8 path"),
        ],
        None,
    );
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "v"];
    git(identity.into_iter().chain(commit), Some(path));
}

fn beads_refs(path: &Path) -> String {
    let output = beadroll_test_support::git_command()
        .args(["for-each-ref", "refs/beads"])
        .current_dir(path)
        .output()
        .expect("git starts");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn named_config() -> String {
    let config = json!({"workspace": "named-ws", "remote": "upstream"});
    json_line(&config) + "\n"
}

fn remote(info: &str) -> String {
    let info = parse_json(info).expect("info prints JSON");
    let remote = info.get("remote").and_then(Json::as_str);
    remote
        .unwrap_or_else(|| panic!("no remote in {info:?}"))
        .to_owned()
}

#[test]
fn relative_tracked_remote_works_from_a_subdirectory() {
    let sandbox = crate::sandbox();
    sandbox.bare("tracker.git");
    let machine = Machine::new(&sandbox, "rel");
    std::fs::create_dir(machine.checkout().join("src")).unwrap();
    let made = machine.run([
        "init",
        "--prefix",
        "ex",
        "--tracked",
        "--remote",
        "../tracker.git",
        "--json",
    ]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let top = machine.run(["sync", "--json"]);
    assert_eq!(top.returncode(), 0, "{}", top.stderr);
    let sub = machine
        .cmd(["sync", "--json"])
        .cwd(machine.checkout().join("src"))
        .run();
    assert_eq!(
        sub.returncode(),
        0,
        "the same tracked remote fails from src/: {}",
        sub.stderr
    );
}

#[test]
fn relative_remote_given_to_init_in_a_subdirectory_works_from_the_top() {
    let sandbox = crate::sandbox();
    for (tracked, shown) in [(true, "True"), (false, "False")] {
        let tracker = sandbox.bare(&format!("tracker-{shown}.git"));
        let machine = Machine::new(&sandbox, &format!("typed-{shown}"));
        std::fs::create_dir(machine.checkout().join("src")).unwrap();
        let name = tracker
            .file_name()
            .expect("a name")
            .to_str()
            .expect("UTF-8");
        let typed = format!("../../{name}");
        let mut args = vec!["init", "--prefix", "ex", "--remote", &typed, "--json"];
        if tracked {
            args.push("--tracked");
        }
        let made = machine.cmd(args).cwd(machine.checkout().join("src")).run();
        assert_eq!(made.returncode(), 0, "tracked={shown}: {}", made.stderr);
        let info = machine.run(["info", "--json"]);
        assert_eq!(info.returncode(), 0, "tracked={shown}: {}", info.stderr);
        assert_eq!(
            remote(&info.stdout),
            tracker.to_str().expect("a UTF-8 path"),
            "tracked={shown}"
        );
        let top = machine.run(["sync", "--json"]);
        assert_eq!(
            top.returncode(),
            0,
            "tracked={shown}: the remote given in src/ is lost at the top: {}",
            top.stderr
        );
    }
}

#[test]
fn named_remote_with_a_relative_url_works_from_a_subdirectory() {
    let sandbox = crate::sandbox();
    sandbox.bare("tracker.git");
    let machine = Machine::new(&sandbox, "named-rel");
    let src = machine.checkout().join("src");
    std::fs::create_dir(&src).unwrap();
    let add = ["remote", "add", "tr", "../tracker.git"];
    git(add, Some(machine.checkout()));
    git(["ls-remote", "tr"], Some(&src));
    let init = machine.run(["init", "--prefix", "ex"]);
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    let sub = machine
        .cmd(["sync", "--remote", "tr", "--json"])
        .cwd(&src)
        .run();
    assert_eq!(sub.returncode(), 0, "{}", sub.stderr);
}

#[test]
fn configured_remote_name_wins_over_a_same_named_directory() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "shadow");
    let team = sandbox.bare("team.git");
    let team_path = team.to_str().expect("a UTF-8 path");
    git(
        ["remote", "add", "upstream", team_path],
        Some(machine.checkout()),
    );
    let config = machine.checkout().join(".beadroll.json");
    std::fs::write(config, named_config()).unwrap();
    let vendored = machine.checkout().join("upstream");
    nested_repository(&vendored);
    let init = machine.run(["init", "--prefix", "ex"]);
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    let info = machine.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    assert_eq!(remote(&info.stdout), team_path);
    let synced = machine.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert_eq!(
        beads_refs(&vendored),
        "",
        "the journal was pushed into a repository inside the checkout"
    );
    let published = beads_refs(&team);
    assert!(
        published.contains("refs/beads/journal"),
        "no journal in {published:?}"
    );
}

#[test]
fn a_directory_named_like_the_remote_does_not_let_two_machines_claim_one_issue() {
    let sandbox = crate::sandbox();
    let team = sandbox.bare("team.git");
    let team_path = team.to_str().expect("a UTF-8 path");
    let config = named_config();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    for machine in [&a, &b] {
        git(
            ["remote", "add", "upstream", team_path],
            Some(machine.checkout()),
        );
        std::fs::write(machine.checkout().join(".beadroll.json"), &config).unwrap();
    }
    nested_repository(&a.checkout().join("upstream"));
    let src = a.checkout().join("src");
    std::fs::create_dir(&src).unwrap();
    let init = a.cmd(["init", "--prefix", "ex"]).cwd(&src).run();
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    let key = printed_id(a.cmd(["create", "shared work"]).cwd(&src).json());
    a.cmd(["sync"]).cwd(&src).json();
    let init = b.run(["init", "--prefix", "ex"]);
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    b.bead(["sync"]);
    let first = a.run(["claim", &key, "--json"]);
    assert_eq!(first.returncode(), 0, "{}", first.stderr);
    let second = b.run(["claim", &key, "--json"]);
    let shown: String = second.stdout.trim().chars().take(200).collect();
    assert_ne!(
        second.returncode(),
        0,
        "B was granted a claim A already holds: {shown}"
    );
    assert_eq!(code(&second), "ALREADY_CLAIMED", "{}", second.stderr);
}
