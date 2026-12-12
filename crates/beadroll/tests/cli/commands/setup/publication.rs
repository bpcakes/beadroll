use std::path::Path;

use beadroll_test_support::{Invocation, Machine, code, git, parse_json, path_text};

use super::{commit, json, refs};

#[test]
fn init_acknowledges_publication_but_repeat_and_join_do_not_claim_a_push() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let run = a.run(["init"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let expected = format!(
        "Published to {} (refs/beads/journal)",
        sandbox.origin().display()
    );
    assert!(
        run.stdout.lines().any(|line| line == expected),
        "{}",
        run.stdout
    );
    assert!(
        !git(
            [
                "ls-remote",
                path_text(sandbox.origin()),
                "refs/beads/journal"
            ],
            None
        )
        .is_empty()
    );

    let repeated = a.run(["init"]);
    assert_eq!(repeated.returncode(), 0, "{}", repeated.stderr);
    assert!(
        !repeated.stdout.contains("Published to"),
        "{}",
        repeated.stdout
    );
    let b = Machine::new(&sandbox, "b");
    let joined = b.run(["init"]);
    assert_eq!(joined.returncode(), 0, "{}", joined.stderr);
    assert!(joined.stdout.contains("joined it"), "{}", joined.stdout);
    assert!(!joined.stdout.contains("Published to"), "{}", joined.stdout);
}

#[test]
fn init_acknowledges_the_chosen_remote_and_ref() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let remote = sandbox.bare("tracker.git");
    commit(&a, &["remote", "add", "tracker", path_text(&remote)]);
    std::fs::write(
        a.checkout().join(".beadroll.json"),
        r#"{"workspace":"publication-test","ref":"refs/beads/custom"}"#,
    )
    .unwrap();
    let run = a.run(["init", "--remote", "tracker"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let expected = format!("Published to {} (refs/beads/custom)", remote.display());
    assert!(
        run.stdout.lines().any(|line| line == expected),
        "{}",
        run.stdout
    );
    assert!(!git(["ls-remote", path_text(&remote), "refs/beads/custom"], None).is_empty());
    assert!(
        git(
            ["ls-remote", path_text(sandbox.origin()), "refs/beads/*"],
            None
        )
        .is_empty()
    );
}

#[test]
fn a_tracker_without_a_remote_cannot_sync() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    commit(&a, &["remote", "remove", "origin"]);
    let init = a.run(["init", "--prefix", "ex"]);
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    a.bead(["create", "local only"]);
    let before = a.export();
    let synced = a.run(["sync", "--json"]);
    assert_eq!(code(&synced), "NO_REMOTE", "{}", synced.stderr);
    assert_eq!(a.export(), before);
}

#[test]
fn offline_init_and_init_without_a_remote_do_not_acknowledge_publication() {
    for offline in [true, false] {
        let sandbox = crate::sandbox();
        let a = Machine::new(&sandbox, "a");
        let args = if offline {
            vec!["init", "--offline"]
        } else {
            commit(&a, &["remote", "remove", "origin"]);
            vec!["init"]
        };
        let run = a.run(args);
        assert_eq!(run.returncode(), 0, "{}", run.stderr);
        assert!(!run.stdout.contains("Published to"), "{}", run.stdout);
        if offline {
            assert!(
                run.stdout.contains("1 event not yet published"),
                "{}",
                run.stdout
            );
        }
        assert!(
            git(
                ["ls-remote", path_text(sandbox.origin()), "refs/beads/*"],
                None
            )
            .is_empty()
        );
    }
}

#[test]
fn failed_init_publication_keeps_the_warning_without_an_acknowledgment() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let run = a
        .cmd(["init"])
        .env("BEAD_FAILPOINTS", "publish.result=error(REMOTE_REFUSED)")
        .run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let said = "not yet published (REMOTE_REFUSED)";
    assert_eq!(run.stdout.matches(said).count(), 1, "{}", run.stdout);
    assert!(
        run.stdout.contains("1 event not yet published"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("Published to"), "{}", run.stdout);
    assert!(
        git(
            ["ls-remote", path_text(sandbox.origin()), "refs/beads/*"],
            None
        )
        .is_empty()
    );
}

#[test]
fn init_json_remains_a_single_document_without_human_acknowledgments() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let run = a.run(["init", "--json"]);
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    let result = parse_json(&run.stdout).expect("one JSON document");
    assert_eq!(result["imported"].as_i64(), Some(0));
    assert!(result.get("unpublished").is_none(), "{result:?}");
    assert!(!run.stdout.contains("Published to"), "{}", run.stdout);
}

#[test]
fn a_remote_pushed_to_by_origins_url_is_not_forgotten_as_origin() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let origin = path_text(sandbox.origin());
    let pushed = sandbox.bare("push.git");
    let rewrite = format!("url.{}.pushInsteadOf", path_text(&pushed));
    commit(&a, &["config", &rewrite, origin]);
    let tracker = sandbox.bare("tracker.git");
    commit(&a, &["remote", "add", "tracker", path_text(&tracker)]);
    commit(&a, &["remote", "set-url", "--push", "tracker", origin]);
    let synced = a.run(["sync", "--remote", "tracker", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    json(&a, &["create", "after"]);
    assert_eq!(
        refs(&pushed),
        "",
        "a later command reached origin's URL as origin"
    );
}

#[test]
fn a_remote_rewritten_away_from_origin_is_not_forgotten_as_origin() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let before = sandbox.journal_tip();
    let coord = sandbox.bare("coord.git");
    let link = sandbox.root().join("link.git");
    std::os::unix::fs::symlink(sandbox.origin(), &link).expect("a link");
    let rule = format!("url.{}.insteadOf", path_text(&coord));
    commit(&a, &["config", &rule, path_text(&link)]);
    commit(&a, &["remote", "add", "tracker", path_text(&link)]);
    json(&a, &["sync", "--remote", "tracker"]);
    json(&a, &["create", "after"]);
    assert_eq!(
        sandbox.journal_tip(),
        before,
        "a write after the sync went to origin"
    );
}

fn unpublished_count(info: Invocation<'_>) -> i64 {
    let run = info.run();
    run.assert_ok();
    parse_json(&run.stdout).unwrap()["unpublished"]
        .as_i64()
        .unwrap_or(0)
}

#[test]
fn the_unpublished_count_is_of_the_remote_chosen_now() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let coord = sandbox.root().join("coord.git");
    git(["init", "-q", "--bare", path_text(&coord)], None);
    git(
        ["remote", "add", "coord", path_text(&coord)],
        Some(a.checkout()),
    );
    let unpublished = |remote: Option<&str>| {
        let mut cmd = a.cmd(["info", "--json"]);
        if let Some(remote) = remote {
            cmd = cmd.env("BEAD_REMOTE", remote);
        }
        unpublished_count(cmd)
    };
    a.bead(["sync", "--remote", "coord"]);
    a.bead(["create", "only on coord"]);
    assert_eq!(unpublished(None), 0);
    assert!(unpublished(Some("origin")) >= 1, "origin lacks the create");
    let synced = a.bead(["sync", "--remote", "origin"]).unwrap();
    assert_eq!(synced["pushed"].as_i64(), Some(1), "{synced:?}");
    assert_eq!(unpublished(None), 0);
}

#[test]
fn clones_spelling_one_origin_apart_count_one_publication() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let second = sandbox.root().join("second");
    let slashed = format!("{}/", path_text(sandbox.origin()));
    git(["clone", "-q", &slashed, path_text(&second)], None);
    let unpublished = |dir: &Path| unpublished_count(a.cmd(["info", "--json"]).cwd(dir));
    let made = a
        .cmd(["create", "from the second clone", "--json"])
        .cwd(&second)
        .run();
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    assert_eq!(
        unpublished(a.checkout()),
        0,
        "the first clone counts the second's publish"
    );
    a.bead(["create", "from the first"]);
    assert_eq!(
        unpublished(&second),
        0,
        "the second clone counts the first's publish"
    );
}
