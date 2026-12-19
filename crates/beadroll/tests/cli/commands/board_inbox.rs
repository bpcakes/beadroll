mod hardening;

use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Sandbox, path_text};

use super::board_fixture::make_bare_remote;

pub(super) fn init_named_board(
    sandbox: &Sandbox,
    root: &Path,
    work: &Path,
    home: &Path,
    name: &str,
    alias: &str,
    prefix: &str,
) {
    let remote = make_bare_remote(root, &format!("{name}.git"));
    let remote_str = path_text(&remote);
    sandbox
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", alias, "--prefix", prefix,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
}

pub(super) fn setup_two_boards(sandbox: &Sandbox, root: &Path) -> (PathBuf, PathBuf) {
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    init_named_board(sandbox, root, &work, &home, "board-a", "alpha", "alp");
    init_named_board(sandbox, root, &work, &home, "board-b", "beta", "bet");
    (work, home)
}

#[test]
fn board_pending_and_queue_alias_coalesce_and_rank_across_all_boards() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-pending-multi");
    let (work, home) = setup_two_boards(&sandbox, &root);

    // On alpha: question awaiting georg (twice, via thread_open + reply --ask -> coalesced to 1 row).
    let q = sandbox
        .cmd([
            "board",
            "post",
            "eng",
            "Question for Georg",
            "--board",
            "alpha",
            "--kind",
            "question",
            "--ask",
            "georg",
            "--as",
            "orch-a",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let q_tid = q["id"].as_str().unwrap().to_owned();
    sandbox
        .cmd([
            "board",
            "reply",
            q_tid.as_str(),
            "Second ping",
            "--board",
            "alpha",
            "--ask",
            "georg",
            "--as",
            "bob",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();

    // On beta: blocker awaiting georg (must sort BEFORE alpha's question under --all-boards!).
    let b = sandbox
        .cmd([
            "board",
            "post",
            "ops",
            "Prod blocker",
            "--board",
            "beta",
            "--kind",
            "blocker",
            "--ask",
            "georg",
            "--as",
            "orch-b",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let b_tid = b["id"].as_str().unwrap().to_owned();

    // Test `queue` alias with `--all-boards`!
    let queued = sandbox
        .cmd(["board", "queue", "--all-boards", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(queued["count"].as_i64(), Some(2), "{queued:?}");
    let items = queued["items"].as_array().unwrap();
    assert_eq!(items[0]["id"].as_str(), Some(b_tid.as_str()));
    assert_eq!(items[0]["board"].as_str(), Some("beta"));
    assert_eq!(items[0]["kind"].as_str(), Some("blocker"));
    assert_eq!(items[1]["id"].as_str(), Some(q_tid.as_str()));
    assert_eq!(items[1]["board"].as_str(), Some("alpha"));
    assert_eq!(items[1]["requesters"].as_array().unwrap().len(), 2);

    // `--kind blocker` filters cleanly; human output renders cleanly.
    let filtered = sandbox
        .cmd([
            "board",
            "pending",
            "--all-boards",
            "--kind",
            "blocker",
            "--as",
            "georg",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(filtered["count"].as_i64(), Some(1));

    let human = sandbox
        .cmd(["board", "queue", "--all-boards", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    human.assert_ok();
    assert!(human.stdout.contains("[blocker]"), "{}", human.stdout);
    assert!(human.stdout.contains(&b_tid), "{}", human.stdout);
    assert!(human.stdout.contains(&q_tid), "{}", human.stdout);
}

#[test]
fn board_inbox_supports_peek_commit_all_boards_limit_and_32k_body_truncation() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-delivery");
    let (work, home) = setup_two_boards(&sandbox, &root);

    // Post a >32 KiB 4-byte UTF-8 body prefixed by 1 ASCII byte so 32,768 lands mid-codepoint!
    let mut big_body = String::from("a");
    big_body.push_str(&"😀".repeat(9_000)); // 36,001 bytes (> 32 KiB budget, < 64 KiB max)
    let big_file = work.join("big.txt");
    std::fs::write(&big_file, &big_body).unwrap();
    let big_post = sandbox
        .cmd([
            "board", "post", "ops", "--file", "big.txt", "--board", "beta", "--kind", "blocker",
            "--ask", "georg", "--as", "orch-b",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let big_tid = big_post["id"].as_str().unwrap().to_owned();

    let small_post = sandbox
        .cmd([
            "board",
            "post",
            "eng",
            "Small note @georg",
            "--board",
            "alpha",
            "--as",
            "orch-a",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let small_tid = small_post["id"].as_str().unwrap().to_owned();

    // 1. `--peek` delivers the truncated 32 KiB item first, does NOT advance cursor.
    let peeked = sandbox
        .cmd(["board", "inbox", "--all-boards", "--peek", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(peeked["peek"], Json::Bool(true));
    assert_eq!(peeked["delivered"].as_i64(), Some(1), "{peeked:?}");
    assert_eq!(peeked["total_unseen"].as_i64(), Some(2));
    assert_eq!(peeked["has_more"], Json::Bool(true));
    assert_eq!(
        peeked["items"][0]["thread_id"].as_str(),
        Some(big_tid.as_str())
    );
    assert_eq!(peeked["items"][0]["truncated"], Json::Bool(true));
    assert!(peeked["items"][0]["body"].as_str().unwrap().len() <= 32 * 1024);

    // Human `--peek` prints truncation read hint and does not advance cursor.
    let peek_human = sandbox
        .cmd(["board", "inbox", "--all-boards", "--peek", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
    peek_human.assert_ok();
    assert!(
        peek_human
            .stdout
            .contains("[truncated; run `bead board read --thread "),
        "{}",
        peek_human.stdout
    );
    assert!(
        peek_human
            .stdout
            .contains("--peek did not advance your cursor"),
        "{}",
        peek_human.stdout
    );

    // 2. First committing `inbox` delivers the big item and advances beta's cursor.
    let first = sandbox
        .cmd(["board", "inbox", "--all-boards", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(first["delivered"].as_i64(), Some(1));
    assert_eq!(
        first["items"][0]["thread_id"].as_str(),
        Some(big_tid.as_str())
    );
    assert_eq!(first["has_more"], Json::Bool(true));

    // 3. Second committing `inbox` delivers the remaining alpha item.
    let second = sandbox
        .cmd(["board", "inbox", "--all-boards", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(second["delivered"].as_i64(), Some(1), "{second:?}");
    assert_eq!(
        second["items"][0]["thread_id"].as_str(),
        Some(small_tid.as_str())
    );
    assert_eq!(second["items"][0]["truncated"], Json::Bool(false));
    assert_eq!(second["has_more"], Json::Bool(false));

    // 4. Third `inbox` is completely clear!
    let clear = sandbox
        .cmd(["board", "inbox", "--all-boards", "--as", "georg"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(clear["delivered"].as_i64(), Some(0));
    assert_eq!(clear["total_unseen"].as_i64(), Some(0));
}

#[test]
fn multi_board_reads_probe_once_and_keep_replica_specific_callers() {
    use beadroll_test_support::{executable, git_on_path, prepend_path, shell_quoted};

    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-caller-probes");
    let (work, home) = setup_two_boards(&sandbox, &root);
    let mut handles = Vec::new();
    for alias in ["alpha", "beta"] {
        let identity = sandbox
            .cmd(["board", "whoami", "--board", alias])
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .env("GIT_CEILING_DIRECTORIES", &root)
            .env("BEAD_AGENT", "claude")
            .expect_json();
        let handle = identity["handle"].as_str().unwrap();
        handles.push(handle.to_owned());
        sandbox
            .cmd([
                "board",
                "post",
                "eng",
                "request",
                "--board",
                alias,
                "--ask",
                handle,
                "--as",
                "alice",
                "--offline",
            ])
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .expect_json();
    }

    assert_ne!(handles[0], handles[1]);

    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = root.join("probes");
    executable(
        bin.join("ps"),
        format!(
            "#!/bin/sh\necho ps >> {}\necho '0 /usr/bin/claude'\n",
            shell_quoted(&log)
        ),
    );
    executable(
        bin.join("git"),
        format!(
            r#"#!/bin/sh
if [ "$1" = config ] && [ "$2" = --get-regexp ]; then echo project >> {}; fi
exec {} "$@"
"#,
            shell_quoted(&log),
            shell_quoted(git_on_path())
        ),
    );
    let cursor = root.join("cursor.json");
    for (args, count) in [
        (&["pending"][..], "count"),
        (&["inbox", "--peek"], "delivered"),
        (
            &[
                "wait",
                "--inbox",
                "--cursor-file",
                path_text(&cursor),
                "--timeout",
                "3s",
            ],
            "count",
        ),
    ] {
        std::fs::write(&log, b"").unwrap();
        let doc = sandbox
            .cmd(
                ["board"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain(["--local", "--all-boards"]),
            )
            .cwd(&work)
            .env("BEAD_HOME", &home)
            .env("GIT_CEILING_DIRECTORIES", &root)
            .env("PATH", prepend_path(&bin))
            .expect_json();
        assert_eq!(doc[count].as_i64(), Some(2), "{args:?}: {doc:?}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "ps\nproject\n",
            "{args:?}"
        );
    }
}
