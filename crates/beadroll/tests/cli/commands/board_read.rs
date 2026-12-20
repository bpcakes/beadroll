mod edge_cases;

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, RetractState, ThreadStatus, encode_board_event, short_id_digest,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::Deadline;
use beadroll_store::{BoardStore, append_board_events_locked, uuid7_at_millis};
use beadroll_test_support::{Json, json_find, path_text, prepend_path};

use super::board_fixture::{
    BoardCli, detached_settings, make_bare_remote, make_ps_stub, remote_ref_oid,
};

fn append_events(cli: &BoardCli<'_>, alias: &str, events: &[BoardEvent]) {
    let settings = detached_settings(&cli.home, &cli.work);
    let store = BoardStore::open_alias(settings, alias).unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let lines: Vec<Vec<u8>> = events
        .iter()
        .map(|ev| encode_board_event(ev).unwrap())
        .collect();
    let _ = append_board_events_locked(&lock, &lines).unwrap();
}

#[test]
fn board_prime_emits_zero_journal_or_remote_text_and_pull_only_leaves_remote_unchanged() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-prime-isolation");
    let cli = BoardCli::in_root(&sandbox, &root);
    let path_env = prepend_path(&make_ps_stub(&root));

    let sentinels = [
        "secret-remote-sentinel-6644",
        "SECRET_BODY_SENTINEL_9911",
        "secret-chan-sentinel-8822",
        "forged-author-7733",
    ];
    let remote = make_bare_remote(&root, &format!("{}.git", sentinels[0]));
    let remote_str = path_text(&remote);

    let init = cli.expect_json([
        "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "georg",
    ]);
    let replica = ReplicaId::parse(init["replica"].as_str().unwrap()).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    append_events(
        &cli,
        "team",
        &[BoardEvent {
            id: uuid7_at_millis(now_ms),
            replica,
            deps: Vec::new(),
            actor: ActorMeta::named(sentinels[3]),
            op: BoardOp::ThreadOpen {
                channel: sentinels[2].to_owned(),
                body: format!("{}\x1b[31m\u{202e}", sentinels[1]),
                kind: "approval".to_owned(),
                awaiting: vec!["georg".to_owned()],
            },
        }],
    );

    let tip_before = remote_ref_oid(&remote);
    let prime_human = cli.human_cmd(&path_env, ["board", "prime"]).run();
    prime_human.assert_ok();
    assert!(
        prime_human.stdout.contains("Never post secrets"),
        "{}",
        prime_human.stdout
    );
    assert!(
        prime_human.stdout.contains("1 pending awaiting you"),
        "{}",
        prime_human.stdout
    );
    for sentinel in sentinels {
        assert!(!prime_human.stdout.contains(sentinel), "leaked {sentinel}");
    }

    let prime_json = cli.human_cmd(&path_env, ["board", "prime", "--json"]).run();
    prime_json.assert_ok();
    for sentinel in sentinels {
        assert!(
            !prime_json.stdout.contains(sentinel),
            "JSON leaked {sentinel}"
        );
    }
    let doc = beadroll_test_support::parse_json(&prime_json.stdout).unwrap();
    assert_eq!(doc["board"].as_str(), Some("team"));
    assert_eq!(doc["handle"].as_str(), Some("georg"));
    assert_eq!(doc["counts"]["pending"].as_i64(), Some(1));
    assert_eq!(doc["counts"]["unread"].as_i64(), Some(1));
    assert_eq!(doc["counts"]["open_threads"].as_i64(), Some(1));
    assert_prime_at_narrow_widths(&cli, &path_env, &sentinels);

    cli.expect_json(["board", "channels"]);
    cli.expect_json(["board", "read"]);
    assert_eq!(remote_ref_oid(&remote), tip_before);
}

fn assert_prime_at_narrow_widths(cli: &BoardCli<'_>, path: &std::ffi::OsStr, sentinels: &[&str]) {
    for columns in [20, 40, 80] {
        let narrow = cli
            .human_cmd(path, ["board", "prime", "--local", "--color", "never"])
            .env("COLUMNS", columns.to_string())
            .run();
        narrow.assert_ok();
        let page = &narrow.stdout;
        assert!(!page.contains(['\x1b', '\u{202e}']));
        for line in page.lines() {
            assert!(
                line.chars().count() <= columns || line.split_whitespace().count() == 1,
                "{columns}: {line:?}"
            );
        }
        let words = page.split_whitespace().collect::<Vec<_>>().join(" ");
        for &sentinel in sentinels {
            assert!(!words.contains(sentinel), "leaked {sentinel}");
        }
        for command in ["wait", "ask", "escalate", "retract"] {
            assert!(words.contains(&format!("bead board {command} ")), "{words}");
        }
        assert!(words.contains("Never post secrets"), "{words}");
        assert!(words.contains("1 open thread (1 total)"), "{words}");
        assert!(words.contains("inbox --local --peek"), "{words}");
    }
}

fn seed_read_fixture(cli: &BoardCli<'_>, replica: ReplicaId) -> (String, EventId) {
    let base_ms = 1_765_000_000_000u64;
    let t1 = uuid7_at_millis(base_ms + 10);
    let t1_short = format!("msg-{}", &short_id_digest(t1)[..7]);
    let r1 = uuid7_at_millis(base_ms + 20);
    let t2_retracted = uuid7_at_millis(base_ms + 30);
    let retract_t2 = uuid7_at_millis(base_ms + 40);
    let t3_resolved = uuid7_at_millis(base_ms + 50);
    let resolve_t3 = uuid7_at_millis(base_ms + 60);
    let t4_collision = uuid7_at_millis(base_ms + 70);

    append_events(
        cli,
        "team",
        &[
            BoardEvent {
                id: t1,
                replica,
                deps: vec![],
                actor: ActorMeta::named("orch-alpha"),
                op: BoardOp::ThreadOpen {
                    channel: "alpha/decisions".to_owned(),
                    body: "line1\tindented\nline2\r\x07\u{0085}\u{202e}spoof".to_owned(),
                    kind: "approval".to_owned(),
                    awaiting: vec!["georg".to_owned()],
                },
            },
            BoardEvent {
                id: r1,
                replica,
                deps: vec![t1],
                actor: ActorMeta::named("georg"),
                op: BoardOp::MessageAdd {
                    thread_uid: t1,
                    body: "Looks good\n\tapproved".to_owned(),
                    reply_to: Some(t1),
                    await_delta: Default::default(),
                },
            },
            BoardEvent {
                id: t2_retracted,
                replica,
                deps: vec![r1],
                actor: ActorMeta::named("alice"),
                op: BoardOp::ThreadOpen {
                    channel: "retracted-only".to_owned(),
                    body: "DO_NOT_SHOW_RETRACTED_BODY".to_owned(),
                    kind: "fyi".to_owned(),
                    awaiting: vec![],
                },
            },
            BoardEvent {
                id: retract_t2,
                replica,
                deps: vec![t2_retracted],
                actor: ActorMeta::named("alice"),
                op: BoardOp::MessageRetract {
                    message_uid: t2_retracted,
                    state: RetractState::Retracted,
                    reason: Some("posted in wrong channel".to_owned()),
                },
            },
            BoardEvent {
                id: t3_resolved,
                replica,
                deps: vec![retract_t2],
                actor: ActorMeta::named("bob"),
                op: BoardOp::ThreadOpen {
                    channel: "resolved-only".to_owned(),
                    body: "Already done".to_owned(),
                    kind: "question".to_owned(),
                    awaiting: vec![],
                },
            },
            BoardEvent {
                id: resolve_t3,
                replica,
                deps: vec![t3_resolved],
                actor: ActorMeta::named("bob"),
                op: BoardOp::ThreadStatus {
                    thread_uid: t3_resolved,
                    status: ThreadStatus::Resolved,
                    reason: Some("answered\x1b\u{202e}".to_owned()),
                },
            },
            BoardEvent {
                id: t4_collision,
                replica,
                deps: vec![resolve_t3],
                actor: ActorMeta::named("carol"),
                op: BoardOp::ThreadOpen {
                    channel: t1_short.clone(),
                    body: "channel named like thread id".to_owned(),
                    kind: "blocker".to_owned(),
                    awaiting: vec![],
                },
            },
        ],
    );
    (t1_short, t2_retracted)
}

#[test]
fn empty_channels_keeps_the_all_option_visible_on_narrow_and_colored_terminals() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-empty-channels");
    let cli = BoardCli::in_root(&sandbox, &root);
    cli.init_named_board(&root, "empty", "team", "msg");
    for color in ["never", "always"] {
        let run = cli
            .cmd(["board", "channels", "--local", "--color", color])
            .env("COLUMNS", "20")
            .run();
        run.assert_ok();
        assert!(run.stdout.contains("--all"), "{}", run.stdout);
        assert!(!run.stdout.contains("\x1b[2m"), "{}", run.stdout);
        if color == "never" {
            assert!(
                run.stdout.lines().all(|line| line.len() <= 20),
                "{}",
                run.stdout
            );
        }
    }
}

fn assert_channel_rows(cli: &BoardCli<'_>, channels: &Json, t1_short: &str) {
    let run = cli
        .cmd(["board", "channels", "--local", "--all", "--color", "never"])
        .env("COLUMNS", "80")
        .run();
    run.assert_ok();
    let line_for = |name: &str| {
        run.stdout
            .lines()
            .find(|line| line.starts_with(name))
            .unwrap()
    };
    let first = line_for("alpha/decisions");
    let second = line_for(t1_short);
    assert!(first.contains("2 messages"), "{first}");
    assert!(second.contains("1 message"), "{second}");
    assert_eq!(first.find("2 messages"), second.find("1 message"));
    let latest = |channel: &str| {
        json_find(channels, "channel", channel)["latest_at"]
            .as_str()
            .unwrap()
    };
    let first_time = first.find(latest("alpha/decisions")).unwrap();
    assert_eq!(second.find(latest(t1_short)), Some(first_time));
    assert!(
        line_for("retracted-only").contains("0 messages"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("1970-01-01"), "{}", run.stdout);
    assert!(!run.stdout.contains("message(s)"));

    for width in [20, 40] {
        let narrow = cli
            .cmd(["board", "channels", "--local", "--all"])
            .env("COLUMNS", width.to_string())
            .run();
        narrow.assert_ok();
        for line in narrow.stdout.lines() {
            assert!(line.chars().count() <= width, "{width}: {line:?}");
        }
        assert!(narrow.stdout.contains("alpha/decisions"));
        assert!(narrow.stdout.contains("1 retracted"));
    }
}

fn assert_channels_and_disambiguation(cli: &BoardCli<'_>, t1_short: &str) {
    let active_ch = cli.expect_json(["board", "channels", "--local"]);
    let names: Vec<&str> = active_ch["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"alpha/decisions") && names.contains(&t1_short));
    assert!(!names.contains(&"resolved-only") && !names.contains(&"retracted-only"));

    let all_ch = cli.expect_json(["board", "channels", "--all", "--local"]);
    assert_channel_rows(cli, &all_ch["channels"], t1_short);
    assert_eq!(
        json_find(&all_ch["channels"], "channel", "retracted-only")["retracted"].as_i64(),
        Some(1)
    );
    assert_eq!(
        json_find(&all_ch["channels"], "channel", "resolved-only")["resolved"].as_i64(),
        Some(1)
    );

    cli.run(["board", "read", t1_short, "--local", "--json"])
        .assert_exit(1)
        .assert_error_code("AMBIGUOUS_TARGET");
    let ambiguous = cli.run(["board", "read", t1_short, "--local"]);
    ambiguous.assert_exit(1);
    assert!(
        ambiguous.stderr.contains(&format!("Thread: {t1_short}")),
        "{}",
        ambiguous.stderr
    );

    let by_ch = cli.expect_json(["board", "read", "--channel", t1_short, "--local"]);
    assert_eq!(by_ch["mode"].as_str(), Some("list"));
    assert_eq!(by_ch["total"].as_i64(), Some(1));

    let by_thread = cli.run(["board", "read", "--thread", t1_short, "--local"]);
    by_thread.assert_ok();
    assert!(
        by_thread.stdout.contains("line1\tindented\n    line2"),
        "{}",
        by_thread.stdout
    );
    assert!(
        by_thread.stdout.contains("\\x0d")
            && by_thread.stdout.contains("\\x07")
            && by_thread.stdout.contains("\\x85")
            && by_thread.stdout.contains("\\u202e"),
        "{}",
        by_thread.stdout
    );
    assert!(!by_thread.stdout.contains('\r') && !by_thread.stdout.contains('\u{202e}'));
}

fn assert_previews_and_thread_details(cli: &BoardCli<'_>, t1_short: &str, all: &Json) {
    let row = json_find(&all["threads"], "id", t1_short);
    assert!(row["body"].as_str().unwrap().contains("\nline2"));
    let list = cli.run(["board", "read", "--local", "--all"]);
    list.assert_ok();
    assert!(list.stdout.contains(row["latest_at"].as_str().unwrap()));
    assert!(list.stdout.contains("line1\\x09indented..."));
    assert!(!list.stdout.contains("line2"));
    assert!(!list.stdout.contains("DO_NOT_SHOW_RETRACTED_BODY"));
    assert!(list.stdout.contains("  1 reply  awaiting"));
    assert!(list.stdout.contains("0 replies"));

    let limited = cli.run(["board", "read", "--local", "--limit", "1"]);
    limited.assert_ok();
    assert!(limited.stdout.contains("1 more thread not shown"));
    let thread = cli.run([
        "board", "read", "--local", "--thread", t1_short, "--limit", "1",
    ]);
    thread.assert_ok();
    assert!(thread.stdout.contains("line1\tindented\n    line2"));
    assert!(!thread.stdout.contains("Looks good"));
    assert!(thread.stdout.contains("1 more message not shown"));

    let resolved = json_find(&all["threads"], "channel", "resolved-only");
    let args = [
        "board",
        "read",
        "--thread",
        resolved["id"].as_str().unwrap(),
        "--local",
    ];
    let detail = cli.expect_json(args);
    assert_eq!(
        detail["thread"]["status_reason"].as_str(),
        Some("answered\x1b\u{202e}")
    );
    let human = cli.run(args);
    human.assert_ok();
    assert!(human.stdout.contains("Reason: answered\\x1b\\u202e"));
    assert!(!human.stdout.contains(['\x1b', '\u{202e}']));
}

#[test]
fn board_channels_and_read_handle_disambiguation_retraction_and_multiline_sanitization() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-read");
    let cli = BoardCli::in_root(&sandbox, &root);
    let remote = make_bare_remote(&root, "read-board.git");
    let remote_str = path_text(&remote);

    let init = cli.expect_json(["board", "init", "--remote", remote_str, "--alias", "team"]);
    let replica = ReplicaId::parse(init["replica"].as_str().unwrap()).unwrap();
    let (t1_short, t2_retracted) = seed_read_fixture(&cli, replica);

    assert_channels_and_disambiguation(&cli, &t1_short);

    cli.run(["board", "read", "msg-zzzzzzz", "--local", "--json"])
        .assert_exit(1)
        .assert_error_code("THREAD_NOT_FOUND");
    let missing = cli.run(["board", "read", "msg-zzzzzzz", "--local"]);
    missing.assert_exit(1);
    assert!(
        missing.stderr.contains("bead board channels"),
        "{}",
        missing.stderr
    );
    cli.run(["board", "read", "#bad", "--local", "--json"])
        .assert_exit(1)
        .assert_error_code("INVALID_CHANNEL");

    let default_list = cli.expect_json(["board", "read", "--local"]);
    assert_eq!(default_list["total"].as_i64(), Some(2));
    assert!(!format!("{default_list:?}").contains("DO_NOT_SHOW_RETRACTED_BODY"));

    let all_list = cli.expect_json(["board", "read", "--all", "--local"]);
    assert_eq!(all_list["total"].as_i64(), Some(4));
    assert_previews_and_thread_details(&cli, &t1_short, &all_list);
    let t2_uid = t2_retracted.to_string();
    let t2_row = json_find(&all_list["threads"], "uid", &t2_uid);
    assert_eq!(t2_row["root_retracted"], Json::Bool(true));
    assert_eq!(t2_row["body"], Json::Null);

    let retracted_human = cli.run(["board", "read", t2_uid.as_str(), "--local"]);
    retracted_human.assert_ok();
    assert!(
        retracted_human.stdout.contains("[retracted by alice"),
        "{}",
        retracted_human.stdout
    );
    assert!(
        !retracted_human
            .stdout
            .contains("DO_NOT_SHOW_RETRACTED_BODY")
    );

    let blockers = cli.expect_json(["board", "read", "--kind", "blocker", "--local"]);
    assert_eq!(blockers["total"].as_i64(), Some(1));
    assert_eq!(blockers["threads"][0]["kind"].as_str(), Some("blocker"));
}
