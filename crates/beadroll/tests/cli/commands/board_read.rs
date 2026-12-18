mod edge_cases;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_BOARD_REF, RetractState, ThreadStatus,
    encode_board_event, short_id_digest,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Deadline, Env};
use beadroll_store::{BoardStore, Settings, append_board_events_locked, uuid7_at_millis};
use beadroll_test_support::{Json, git, json_find, path_text};

fn make_bare_remote(root: &Path, name: &str) -> PathBuf {
    let remote = root.join(name);
    std::fs::create_dir_all(&remote).unwrap();
    git(["init", "--bare"], Some(&remote));
    remote
}

fn make_ps_stub(root: &Path) -> PathBuf {
    let bin = root.join("ps-stub");
    std::fs::create_dir_all(&bin).unwrap();
    let ps = bin.join("ps");
    std::fs::write(&ps, "#!/bin/sh\nprintf '0 /bin/zsh\\n'\n").unwrap();
    std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn prepend_path(bin: &Path) -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    format!("{}:{existing}", bin.display())
}

fn board_settings(home: &Path, cwd: &Path) -> Arc<Settings> {
    let mut vars = std::collections::BTreeMap::new();
    vars.insert("BEAD_HOME".into(), home.as_os_str().to_os_string());
    if let Some(path) = std::env::var_os("PATH") {
        vars.insert("PATH".into(), path);
    }
    let tmp = cwd.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    vars.insert("TMPDIR".into(), tmp.as_os_str().to_os_string());
    let mut settings = Settings::from_process(
        vars,
        Some(cwd.to_path_buf()),
        home.as_os_str().to_os_string(),
        home.to_path_buf(),
        &|_| None,
    )
    .unwrap();
    settings.git = Env::new(settings.git.vars().clone(), Some(cwd.to_path_buf()), tmp).unwrap();
    Arc::new(settings.detached().unwrap())
}

fn append_events(home: &Path, cwd: &Path, alias: &str, events: &[BoardEvent]) {
    let settings = board_settings(home, cwd);
    let store = BoardStore::open_alias(settings, alias).unwrap();
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let lines: Vec<Vec<u8>> = events
        .iter()
        .map(|ev| encode_board_event(ev).unwrap())
        .collect();
    let _ = append_board_events_locked(&lock, &lines).unwrap();
}

fn remote_ref_oid(remote: &Path) -> String {
    git(["rev-parse", DEFAULT_BOARD_REF], Some(remote))
        .trim()
        .to_owned()
}

fn run_human_cmd(
    work: &Path,
    home: &Path,
    path_env: &str,
    args: &[&str],
) -> beadroll_test_support::Run {
    crate::sandbox()
        .cmd(args.iter().copied())
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("PATH", path_env)
        .env_remove("BEAD_AGENT")
        .env_remove("BEAD_THREAD")
        .env_remove("BEAD_ACTOR")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .run()
}

#[test]
fn board_prime_emits_zero_journal_or_remote_text_and_pull_only_leaves_remote_unchanged() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-prime-isolation");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let path_env = prepend_path(&make_ps_stub(&root));

    let sentinels = [
        "secret-remote-sentinel-6644",
        "SECRET_BODY_SENTINEL_9911",
        "secret-chan-sentinel-8822",
        "forged-author-7733",
    ];
    let remote = make_bare_remote(&root, &format!("{}.git", sentinels[0]));
    let remote_str = path_text(&remote);

    let init = sandbox
        .cmd([
            "board", "init", "--remote", remote_str, "--alias", "team", "--handle", "georg",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let replica = ReplicaId::parse(init["replica"].as_str().unwrap()).unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    append_events(
        &home,
        &work,
        "team",
        &[BoardEvent {
            id: uuid7_at_millis(now_ms),
            replica,
            deps: Vec::new(),
            actor: ActorMeta::named(sentinels[3]),
            op: BoardOp::ThreadOpen {
                channel: sentinels[2].to_owned(),
                body: sentinels[1].to_owned(),
                kind: "approval".to_owned(),
                awaiting: vec!["georg".to_owned()],
            },
        }],
    );

    let tip_before = remote_ref_oid(&remote);
    let prime_human = run_human_cmd(&work, &home, &path_env, &["board", "prime"]);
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

    let prime_json = run_human_cmd(&work, &home, &path_env, &["board", "prime", "--json"]);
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

    sandbox
        .cmd(["board", "channels"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    sandbox
        .cmd(["board", "read"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(remote_ref_oid(&remote), tip_before);
}

fn seed_read_fixture(home: &Path, work: &Path, replica: ReplicaId) -> (String, EventId) {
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
        home,
        work,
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
                    reason: Some("answered".to_owned()),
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

fn assert_channels_and_disambiguation(work: &Path, home: &Path, t1_short: &str) {
    let sandbox = crate::sandbox();
    let active_ch = sandbox
        .cmd(["board", "channels", "--local"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    let names: Vec<&str> = active_ch["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"alpha/decisions") && names.contains(&t1_short));
    assert!(!names.contains(&"resolved-only") && !names.contains(&"retracted-only"));

    let all_ch = sandbox
        .cmd(["board", "channels", "--all", "--local"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(
        json_find(&all_ch["channels"], "channel", "retracted-only")["retracted"].as_i64(),
        Some(1)
    );
    assert_eq!(
        json_find(&all_ch["channels"], "channel", "resolved-only")["resolved"].as_i64(),
        Some(1)
    );

    sandbox
        .cmd(["board", "read", t1_short, "--local", "--json"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run()
        .assert_exit(1)
        .assert_error_code("AMBIGUOUS_TARGET");

    let by_ch = sandbox
        .cmd(["board", "read", "--channel", t1_short, "--local"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    assert_eq!(by_ch["mode"].as_str(), Some("list"));
    assert_eq!(by_ch["total"].as_i64(), Some(1));

    let by_thread = sandbox
        .cmd(["board", "read", "--thread", t1_short, "--local"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run();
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

#[test]
fn board_channels_and_read_handle_disambiguation_retraction_and_multiline_sanitization() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-read");
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = make_bare_remote(&root, "read-board.git");
    let remote_str = path_text(&remote);

    let init = sandbox
        .cmd(["board", "init", "--remote", remote_str, "--alias", "team"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let replica = ReplicaId::parse(init["replica"].as_str().unwrap()).unwrap();
    let (t1_short, t2_retracted) = seed_read_fixture(&home, &work, replica);

    assert_channels_and_disambiguation(&work, &home, &t1_short);

    sandbox
        .cmd(["board", "read", "msg-zzzzzzz", "--local", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("THREAD_NOT_FOUND");
    sandbox
        .cmd(["board", "read", "#bad", "--local", "--json"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run()
        .assert_exit(1)
        .assert_error_code("INVALID_CHANNEL");

    let default_list = sandbox
        .cmd(["board", "read", "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(default_list["total"].as_i64(), Some(2));
    assert!(!format!("{default_list:?}").contains("DO_NOT_SHOW_RETRACTED_BODY"));

    let all_list = sandbox
        .cmd(["board", "read", "--all", "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(all_list["total"].as_i64(), Some(4));
    let t2_uid = t2_retracted.to_string();
    let t2_row = json_find(&all_list["threads"], "uid", &t2_uid);
    assert_eq!(t2_row["root_retracted"], Json::Bool(true));
    assert_eq!(t2_row["body"], Json::Null);

    let retracted_human = sandbox
        .cmd(["board", "read", t2_uid.as_str(), "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .run();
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

    let blockers = sandbox
        .cmd(["board", "read", "--kind", "blocker", "--local"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    assert_eq!(blockers["total"].as_i64(), Some(1));
    assert_eq!(blockers["threads"][0]["kind"].as_str(), Some("blocker"));
}
