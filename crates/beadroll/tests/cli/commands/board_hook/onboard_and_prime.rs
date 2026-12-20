use std::sync::Arc;

use beadroll_git::Deadline;
use beadroll_store::{BoardStore, LockCreate, LockedFile, layout};
use beadroll_test_support::{Json, Machine, json_find, parse_json};

use super::super::board_fixture::BoardCli;
use super::{cursor_entries, detached_settings, init_board, make_bare_remote, store_dir_for};

#[test]
fn narrow_onboarding_preserves_hook_snippets_and_keeps_instructions_legible() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("onboard-widths");
    let cli = BoardCli::in_root(&sandbox, &root);
    let args = ["board", "onboard"];
    let json = cli.expect_json(args);

    for columns in [20, 40, 80] {
        let run = cli.cmd(args).env("COLUMNS", columns.to_string()).run();
        run.assert_ok();
        let page = &run.stdout;
        for guide in json["agents"].as_array().unwrap() {
            let path = guide["config_path"].as_str().unwrap();
            let (_, section) = page.split_once(path).unwrap();
            let end = section.find("\n}").unwrap() + 2;
            let snippet = parse_json(guide["snippet"].as_str().unwrap()).unwrap();
            assert_eq!(parse_json(&section[..end]).unwrap(), snippet, "{path}");
        }
        for line in page.lines() {
            if line.chars().count() > columns {
                assert!(
                    line.split_whitespace().count() == 1 || line.starts_with("\"bead board hook "),
                    "{columns}: {line:?}"
                );
            }
        }
        let words = page.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("exit 0") && words.contains("bead board inbox"),
            "{words}"
        );
        assert!(words.contains("inbox --local --peek"), "{words}");
        let json_at_width = cli
            .cmd(args)
            .env("COLUMNS", columns.to_string())
            .expect_json();
        assert_eq!(json, json_at_width);
    }

    let colored = cli.cmd(args.into_iter().chain(["--color", "always"])).run();
    colored.assert_ok();
    assert!(colored.stdout.contains("\x1b["));
    assert!(!colored.stdout.contains("\x1b[2m"), "{}", colored.stdout);
    assert!(!cli.home.exists());
}

#[test]
fn board_onboard_prints_hands_off_snippets_and_sandbox_hints_for_all_four_harnesses() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-onboard");
    let work = root.join("work");
    let state = root.join("state");
    let cli = BoardCli::new(&sandbox, &work, &state);
    std::fs::create_dir_all(&work).unwrap();

    let all_human = cli.run(["board", "onboard"]);
    all_human.assert_ok();
    for expected in [
        "hands-off",
        "bead board hook claude",
        "bead board hook codex",
        "bead board hook cursor",
        "bead board hook antigravity",
        "~/.gemini/config/hooks.json",
        "PreInvocation",
        "sessionStart",
        "Codex sandbox",
        "Antigravity sandbox",
        "$BEAD_HOME",
        "--offline",
        "inbox --local --peek",
        "bead board sync",
    ] {
        assert!(
            all_human.stdout.contains(expected),
            "missing {expected:?} in onboard output:\n{}",
            all_human.stdout
        );
    }
    assert!(!state.exists(), "board onboard must create no state");

    let all_json = cli.expect_json(["board", "onboard"]);
    assert_eq!(all_json["hands_off"], Json::Bool(true));
    assert_eq!(all_json["agents"].as_array().unwrap().len(), 4);
    assert!(all_json["sandbox_hints"]["codex"].as_str().is_some());
    assert!(all_json["sandbox_hints"]["antigravity"].as_str().is_some());

    for agent in ["claude", "codex", "cursor", "antigravity"] {
        let single = cli.expect_json(["board", "onboard", "--agent", agent]);
        assert_eq!(single["agent"].as_str(), Some(agent));
        let agents = single["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0]["agent"].as_str(), Some(agent));
        assert_eq!(
            agents[0]["hook_command"].as_str(),
            Some(format!("bead board hook {agent}").as_str())
        );
        if matches!(agent, "codex" | "antigravity") {
            assert!(agents[0]["sandbox_hint"].as_str().is_some(), "{single:?}");
        }
    }

    cli.cmd(["board", "onboard", "--agent", "bogus"])
        .run_json()
        .assert_exit(2)
        .assert_error_code("USAGE");
    assert!(!state.exists(), "board onboard must create no state");
}

fn assert_prime_board_outputs(machine: &Machine, target_handle: &str, sentinels: &[&str]) {
    let after_human = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", target_handle)
        .run();
    after_human.assert_ok();
    assert!(
        after_human
            .stdout
            .contains("Boards (offline): alpha (1 pending, 1 unread), beta (0 pending, 0 unread)"),
        "{}",
        after_human.stdout
    );
    assert!(
        after_human.stdout.contains("Codex and Antigravity"),
        "{}",
        after_human.stdout
    );
    for sentinel in sentinels {
        assert!(
            !after_human.stdout.contains(sentinel),
            "prime human leaked {sentinel}: {}",
            after_human.stdout
        );
    }

    let after_json = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", target_handle)
        .expect_json();
    let json_text = beadroll_test_support::compact_json(&after_json);
    for sentinel in sentinels {
        assert!(
            !json_text.contains(sentinel),
            "prime JSON leaked {sentinel}: {json_text}"
        );
    }
    let alpha_entry = json_find(&after_json["boards"], "alias", "alpha");
    assert_eq!(alpha_entry["available"], Json::Bool(true));
    assert_eq!(alpha_entry["pending"].as_i64(), Some(1));
    assert_eq!(alpha_entry["unread"].as_i64(), Some(1));
    assert_eq!(alpha_entry["open_threads"].as_i64(), Some(1));
    let beta_entry = json_find(&after_json["boards"], "alias", "beta");
    assert_eq!(beta_entry["pending"].as_i64(), Some(0));
    assert_eq!(beta_entry["unread"].as_i64(), Some(0));
}

#[test]
fn bead_prime_keeps_format1_unchanged_without_boards_and_adds_lock_free_zero_text_summary_with_boards()
 {
    let (sandbox, machine) = crate::tracker("prime-boards");
    let home = machine.home();
    let work = machine.checkout();

    let before_human = machine.run(["prime"]);
    before_human.assert_ok();
    assert!(!before_human.stdout.contains("Boards (offline)"));
    let before_json = machine.expect_json(["prime"]);
    assert!(before_json.get("boards").is_none(), "{before_json:?}");

    let sentinels = [
        "secret-prime-remote-5511",
        "SECRET_PRIME_BODY_5522",
        "secret-prime-chan-5533",
        "secret-prime-author-5544",
    ];
    let remote_a = make_bare_remote(sandbox.root(), &format!("{}.git", sentinels[0]));
    let remote_b = make_bare_remote(sandbox.root(), "second-board.git");
    let cli = BoardCli::new(&sandbox, work, home);
    init_board(&cli, &remote_a, "alpha");
    init_board(&cli, &remote_b, "beta");

    let target_handle = "claude-prime-boards";
    cli.expect_json([
        "board",
        "post",
        sentinels[2],
        sentinels[1],
        "--board",
        "alpha",
        "--kind",
        "approval",
        "--ask",
        target_handle,
        "--as",
        sentinels[3],
    ]);

    // Hold registry.lock, transport.lock, and ws.lock simultaneously to prove lock-free reads.
    let boards_dir = home.join(layout::BOARDS);
    let reg_lock = LockedFile::open_until(
        &boards_dir.join(layout::BOARD_REGISTRY_LOCK),
        LockCreate::Create,
        Deadline::Never,
        None,
    )
    .unwrap();
    let alpha_dir = store_dir_for(home, "alpha");
    let detached = detached_settings(home, work);
    let alpha_store = BoardStore::open_alias(Arc::clone(&detached), "alpha").unwrap();
    let _transport_lock = alpha_store.lock_transport(Deadline::Never, None).unwrap();
    let _ws_lock = alpha_store.lock_ws(Deadline::Never, None).unwrap();

    assert_prime_board_outputs(&machine, target_handle, &sentinels);
    assert!(
        cursor_entries(&alpha_dir).is_empty(),
        "bead prime must never write files into cursors/"
    );
    drop(_ws_lock);
    drop(_transport_lock);
    drop(reg_lock);

    assert_board_prime_sandbox_hint_and_unavailable_degradation(&machine, home, target_handle);
}

fn assert_board_prime_sandbox_hint_and_unavailable_degradation(
    machine: &Machine,
    home: &std::path::Path,
    target_handle: &str,
) {
    // `bead board prime` also surfaces the sandbox hint in both human and JSON output.
    let board_prime_human = machine
        .cmd(["board", "prime", "--board", "alpha", "--local"])
        .env("BEAD_ACTOR", target_handle)
        .run();
    board_prime_human.assert_ok();
    assert!(
        board_prime_human.stdout.contains("Sandbox note:")
            && board_prime_human.stdout.contains("inbox --local --peek"),
        "{}",
        board_prime_human.stdout
    );
    let board_prime_json = machine
        .cmd(["board", "prime", "--board", "alpha", "--local"])
        .env("BEAD_ACTOR", target_handle)
        .expect_json();
    assert!(
        board_prime_json["sandbox_hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("inbox --local --peek")),
        "{board_prime_json:?}"
    );

    // Damage beta's binding so `bead prime` degrades only beta to `(unavailable)` while alpha stays available.
    let beta_dir = store_dir_for(home, "beta");
    std::fs::remove_file(beta_dir.join(layout::BOARD_BINDING)).unwrap();
    let degraded_human = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", target_handle)
        .run();
    degraded_human.assert_ok();
    assert!(
        degraded_human
            .stdout
            .contains("alpha (1 pending, 1 unread), beta (unavailable)"),
        "{}",
        degraded_human.stdout
    );
    let degraded_json = machine
        .cmd(["prime"])
        .env("BEAD_ACTOR", target_handle)
        .expect_json();
    assert_eq!(
        json_find(&degraded_json["boards"], "alias", "alpha")["available"],
        Json::Bool(true)
    );
    assert_eq!(
        json_find(&degraded_json["boards"], "alias", "beta")["available"],
        Json::Bool(false)
    );
}
