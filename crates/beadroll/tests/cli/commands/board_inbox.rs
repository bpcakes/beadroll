mod hardening;

use std::path::Path;

use beadroll_test_support::{Json, Sandbox, path_text};

use super::board_fixture::BoardCli;

fn setup_two_boards<'s>(sandbox: &'s Sandbox, root: &Path) -> BoardCli<'s> {
    let cli = BoardCli::in_root(sandbox, root);
    cli.init_named_board(root, "board-a", "alpha", "alp");
    cli.init_named_board(root, "board-b", "beta", "bet");
    cli
}

#[test]
fn board_pending_and_queue_alias_coalesce_and_rank_across_all_boards() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-pending-multi");
    let cli = setup_two_boards(&sandbox, &root);

    // On alpha: question awaiting georg (twice, via thread_open + reply --ask -> coalesced to 1 row).
    let q = cli.expect_json([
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
    ]);
    let q_tid = q["id"].as_str().unwrap().to_owned();
    cli.expect_json([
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
    ]);

    // On beta: blocker awaiting georg (must sort BEFORE alpha's question under --all-boards!).
    let b = cli.expect_json([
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
    ]);
    let b_tid = b["id"].as_str().unwrap().to_owned();

    // Test `queue` alias with `--all-boards`!
    let queued = cli.expect_json(["board", "queue", "--all-boards", "--as", "georg"]);
    assert_eq!(queued["count"].as_i64(), Some(2), "{queued:?}");
    let items = queued["items"].as_array().unwrap();
    assert_eq!(items[0]["id"].as_str(), Some(b_tid.as_str()));
    assert_eq!(items[0]["board"].as_str(), Some("beta"));
    assert_eq!(items[0]["kind"].as_str(), Some("blocker"));
    assert_eq!(items[1]["id"].as_str(), Some(q_tid.as_str()));
    assert_eq!(items[1]["board"].as_str(), Some("alpha"));
    assert_eq!(items[1]["requesters"].as_array().unwrap().len(), 2);

    // `--kind blocker` filters cleanly; human output renders cleanly.
    let filtered = cli.expect_json([
        "board",
        "pending",
        "--all-boards",
        "--kind",
        "blocker",
        "--as",
        "georg",
    ]);
    assert_eq!(filtered["count"].as_i64(), Some(1));

    let human = cli.run(["board", "queue", "--all-boards", "--as", "georg"]);
    human.assert_ok();
    assert!(human.stdout.contains(&format!("[blocker] {b_tid} [beta]")));
    assert!(
        human
            .stdout
            .contains(&format!("[question] {q_tid} [alpha]"))
    );
    assert!(human.stdout.contains("(1 reply)"));
}

#[test]
fn pending_previews_and_inbox_hints_keep_the_body_and_caller_intact() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-pending-preview");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "board", "team", "msg");
    let body = format!("{}👨‍👩‍👧‍👦TAIL\nmore", "A".repeat(118));
    for text in [&body, "ab\tcd\u{202e}\nsecond line"] {
        cli.expect_json([
            "board",
            "post",
            "ops",
            text,
            "--ask",
            "georg",
            "--as",
            "alice",
            "--offline",
        ]);
    }

    let args = ["board", "pending", "--local", "--as", "georg"];
    let pending = cli.expect_json(args);
    assert!(
        pending["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["body"].as_str() == Some(&body))
    );
    let human = cli.run(args.into_iter().chain(["--color", "always"]));
    human.assert_ok();
    assert!(human.stdout.starts_with("[fyi] "));
    assert!(
        human
            .stdout
            .contains(&format!("  {}...\n", "A".repeat(117)))
    );
    assert!(human.stdout.contains("  ab\\x09cd\\u202e...\n"));
    assert_eq!(human.stdout.lines().count(), 4);

    let inbox = [
        "board", "inbox", "--local", "--limit", "1", "--color", "always",
    ];
    let peek = cli.run(inbox.into_iter().chain(["--as", "georg", "--peek"]));
    peek.assert_ok();
    assert!(peek.stdout.starts_with("\x1b[33m[awaiting you]"));
    let rerun = "bead board inbox --board team --as georg --local";
    assert!(peek.stdout.contains(&format!("`{rerun} --peek --limit 0`")));
    let committed = cli.cmd(inbox).env("BEAD_ACTOR", "Georg").run();
    committed.assert_ok();
    assert!(committed.stdout.contains(&format!("`{rerun} --limit 1`")));
    assert!(
        committed
            .stdout
            .lines()
            .last()
            .unwrap()
            .starts_with("1 more unread item ")
    );

    let session = cli
        .cmd(inbox.into_iter().chain(["--peek"]))
        .env("BEAD_ACTOR", "")
        .env("BEAD_AGENT", "claude")
        .env("BEAD_THREAD", "sess-42")
        .run();
    session.assert_ok();
    assert!(
        session
            .stdout
            .contains("`bead board inbox --board team --local --peek --limit 0`")
    );
}

fn assert_truncated_inbox_preview(cli: &BoardCli<'_>, tid: &str) {
    let preview = cli.run(["board", "inbox", "--all-boards", "--peek", "--as", "georg"]);
    preview.assert_ok();
    assert!(
        preview
            .stdout
            .contains(&format!("[awaiting you] {tid} [beta]"))
    );
    assert!(preview.stdout.contains("1 more unread item ("));
    assert!(preview.stdout.contains("32 KiB body budget"));
    assert!(!preview.stdout.contains("--limit 0"));
    assert!(
        preview
            .stdout
            .contains("`bead board inbox --all-boards --as georg --limit 1`")
    );
    assert!(preview.stdout.contains(&format!(
        "[truncated; run `bead board read --thread {tid} --board beta --local`"
    )));
    assert!(
        preview
            .stdout
            .contains("--peek did not advance your cursor")
    );
}

#[test]
fn inbox_peek_only_recommends_a_higher_limit_if_the_next_body_fits() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-count-and-bytes");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "team", "team", "msg");
    std::fs::write(cli.work.join("body"), "x".repeat(32 * 1024)).unwrap();
    let post = cli.expect_json([
        "board",
        "post",
        "team",
        "--file",
        "body",
        "--as",
        "alice",
        "--offline",
    ]);
    cli.expect_json([
        "board",
        "reply",
        post["id"].as_str().unwrap(),
        "more",
        "--as",
        "alice",
        "--offline",
    ]);
    let inbox = ["board", "inbox", "--as", "bob", "--peek", "--local"];
    let preview = cli.run(inbox.into_iter().chain(["--limit", "1"]));
    preview.assert_ok();
    assert!(preview.stdout.contains("32 KiB body budget"));
    assert!(!preview.stdout.contains("--limit 0"));
    let rerun = "bead board inbox --board team --as bob --local --limit 1";
    assert!(preview.stdout.contains(&format!("`{rerun}`")));
    let unlimited = cli.expect_json(inbox.into_iter().chain(["--limit", "0"]));
    assert_eq!(unlimited["delivered"].as_i64(), Some(1));
    assert_eq!(unlimited["has_more"], Json::Bool(true));
    let first = cli.expect_json(rerun.split_whitespace().skip(1));
    assert_eq!(first["items"], unlimited["items"]);
    assert_eq!(first["peek"], Json::Bool(false));
    let next = cli.expect_json(inbox);
    assert_eq!(next["items"][0]["body"].as_str(), Some("more"));
}

#[test]
fn board_inbox_supports_peek_commit_all_boards_limit_and_32k_body_truncation() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-delivery");
    let cli = setup_two_boards(&sandbox, &root);

    let head = "x".repeat(32 * 1024 - 10);
    let big_body = format!("{head}👨‍👩‍👧‍👦END");
    let big_file = cli.work.join("big.txt");
    std::fs::write(&big_file, &big_body).unwrap();
    let big_post = cli.expect_json([
        "board", "post", "ops", "--file", "big.txt", "--board", "beta", "--kind", "blocker",
        "--ask", "georg", "--as", "orch-b",
    ]);
    let big_tid = big_post["id"].as_str().unwrap().to_owned();

    let small_post = cli.expect_json([
        "board",
        "post",
        "eng",
        "Small note @georg",
        "--board",
        "alpha",
        "--as",
        "orch-a",
    ]);
    let small_tid = small_post["id"].as_str().unwrap().to_owned();

    // 1. `--peek` delivers the truncated 32 KiB item first, does NOT advance cursor.
    let peeked = cli.expect_json(["board", "inbox", "--all-boards", "--peek", "--as", "georg"]);
    assert_eq!(peeked["peek"], Json::Bool(true));
    assert_eq!(peeked["delivered"].as_i64(), Some(1), "{peeked:?}");
    assert_eq!(peeked["total_unseen"].as_i64(), Some(2));
    assert_eq!(peeked["has_more"], Json::Bool(true));
    assert_eq!(
        peeked["items"][0]["thread_id"].as_str(),
        Some(big_tid.as_str())
    );
    assert_eq!(peeked["items"][0]["truncated"], Json::Bool(true));
    assert_eq!(peeked["items"][0]["body"].as_str(), Some(head.as_str()));
    assert_eq!(
        peeked["items"][0]["priority"].as_str(),
        Some("awaiting_you")
    );

    assert_truncated_inbox_preview(&cli, &big_tid);

    // 2. First committing `inbox` delivers the big item and advances beta's cursor.
    let first = cli.expect_json(["board", "inbox", "--all-boards", "--as", "georg"]);
    assert_eq!(first["delivered"].as_i64(), Some(1));
    assert_eq!(first["items"][0], peeked["items"][0]);
    assert_eq!(
        first["items"][0]["thread_id"].as_str(),
        Some(big_tid.as_str())
    );
    assert_eq!(first["has_more"], Json::Bool(true));

    // 3. Second committing `inbox` delivers the remaining alpha item.
    let second = cli.expect_json(["board", "inbox", "--all-boards", "--as", "georg"]);
    assert_eq!(second["delivered"].as_i64(), Some(1), "{second:?}");
    assert_eq!(
        second["items"][0]["thread_id"].as_str(),
        Some(small_tid.as_str())
    );
    assert_eq!(second["items"][0]["truncated"], Json::Bool(false));
    assert_eq!(second["has_more"], Json::Bool(false));

    // 4. Third `inbox` is completely clear!
    let clear = cli.expect_json(["board", "inbox", "--all-boards", "--as", "georg"]);
    assert_eq!(clear["delivered"].as_i64(), Some(0));
    assert_eq!(clear["total_unseen"].as_i64(), Some(0));
}

#[test]
fn multi_board_reads_probe_once_and_keep_replica_specific_callers() {
    use beadroll_test_support::{executable, git_on_path, prepend_path, shell_quoted};

    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-caller-probes");
    let cli = setup_two_boards(&sandbox, &root);
    let mut handles = Vec::new();
    for alias in ["alpha", "beta"] {
        let identity = cli
            .cmd(["board", "whoami", "--board", alias])
            .env("GIT_CEILING_DIRECTORIES", &root)
            .env("BEAD_AGENT", "claude")
            .expect_json();
        let handle = identity["handle"].as_str().unwrap();
        handles.push(handle.to_owned());
        cli.expect_json([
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
        ]);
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
        let doc = cli
            .cmd(
                ["board"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain(["--local", "--all-boards"]),
            )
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

#[test]
fn board_inbox_mine_skips_project_and_elsewhere_threads_and_preserves_flag_in_hints() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-inbox-mine");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "board", "team", "msg");

    let post = |args: &[&str]| {
        cli.expect_json(["board", "post"].into_iter().chain(args.iter().copied()))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let elsewhere_tid = post(&["random", "Unrelated chatter", "--as", "alice"]);
    let project_tid = post(&["myproj/dev", "Project channel update", "--as", "alice"]);
    let mentioned_tid = post(&["random", "Heads up @georg", "--as", "alice"]);
    let asked_tid = post(&["random", "Need approval", "--ask", "georg", "--as", "bob"]);

    let peek_one = cli
        .cmd([
            "board", "inbox", "--mine", "--limit", "1", "--peek", "--as", "georg",
        ])
        .env("BEAD_PROJECT", "myproj")
        .run();
    peek_one.assert_ok();
    assert!(
        peek_one
            .stdout
            .contains("`bead board inbox --board team --mine --as georg --peek --limit 0`")
            && peek_one.stdout.contains("1 more unread item ("),
        "{}",
        peek_one.stdout
    );

    let run_inbox = |mine_args: &[&str]| {
        cli.cmd(
            ["board", "inbox"]
                .into_iter()
                .chain(mine_args.iter().copied())
                .chain(["--as", "georg"]),
        )
        .env("BEAD_PROJECT", "myproj")
        .expect_json()
    };
    let mine_doc = run_inbox(&["--mine"]);
    assert_eq!(mine_doc["delivered"].as_i64(), Some(2), "{mine_doc:?}");
    assert_eq!(mine_doc["total_unseen"].as_i64(), Some(2));
    assert_eq!(mine_doc["has_more"], Json::Bool(false));
    assert_eq!(
        mine_doc["items"][0]["thread_id"].as_str(),
        Some(asked_tid.as_str())
    );
    assert_eq!(
        mine_doc["items"][1]["thread_id"].as_str(),
        Some(mentioned_tid.as_str())
    );
    assert_eq!(run_inbox(&["--mine"])["delivered"].as_i64(), Some(0));

    let ping = cli.expect_json([
        "board",
        "reply",
        &elsewhere_tid,
        "Pulling in @georg",
        "--as",
        "bob",
    ]);
    let catchup = run_inbox(&["--mine"]);
    assert_eq!(catchup["delivered"].as_i64(), Some(2), "{catchup:?}");
    assert_eq!(
        catchup["items"][0]["id"].as_str(),
        Some(elsewhere_tid.as_str())
    );
    assert_eq!(catchup["items"][1]["id"], ping["id"]);

    let unscoped = run_inbox(&[]);
    assert_eq!(unscoped["delivered"].as_i64(), Some(1), "{unscoped:?}");
    assert_eq!(
        unscoped["items"][0]["thread_id"].as_str(),
        Some(project_tid.as_str())
    );

    // Follow-up replies without a fresh @mention stay eligible across paginated --mine reads.
    let paged_tid = post(&["random", "Paging @georg", "--as", "alice"]);
    let follow = cli.expect_json([
        "board",
        "reply",
        &paged_tid,
        "Ordinary follow-up",
        "--as",
        "alice",
    ]);
    let page1 = run_inbox(&["--mine", "--limit", "1"]);
    assert_eq!(page1["delivered"].as_i64(), Some(1));
    assert_eq!(page1["has_more"], Json::Bool(true));
    let page2 = run_inbox(&["--mine", "--limit", "1"]);
    assert_eq!(page2["delivered"].as_i64(), Some(1));
    assert_eq!(page2["items"][0]["id"], follow["id"]);
    assert_eq!(page2["has_more"], Json::Bool(false));
}
