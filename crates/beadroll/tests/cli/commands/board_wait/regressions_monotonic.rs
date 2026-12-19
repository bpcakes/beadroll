use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, ThreadStatus, encode_board_event};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_store::layout;
use beadroll_test_support::{Json, code, parse_json, path_text, within};
use rustix::process::Signal;

use super::{StreamChild, board_dir, init_board, post_msg, reply_msg};

fn run_cmd(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

pub(super) fn append_raw_events(home: &Path, dir: &str, replica: ReplicaId, events: &[BoardEvent]) {
    let seg_dir = home
        .join(".boards")
        .join(dir)
        .join("events")
        .join(replica.as_str());
    std::fs::create_dir_all(&seg_dir).unwrap();
    let seg_path = seg_dir.join("000001.jsonl");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&seg_path)
        .unwrap();
    for ev in events {
        let encoded = encode_board_event(ev).unwrap();
        file.write_all(&encoded).unwrap();
        file.write_all(b"\n").unwrap();
    }
    let cache = home
        .join(".boards")
        .join(dir)
        .join(layout::BOARD_PROJECTION);
    if cache.exists() {
        let _ = std::fs::remove_file(cache);
    }
}

pub(super) fn fixed_event_id(ms: u64, seq: u16) -> EventId {
    let hex = format!(
        "{:08x}-{:04x}-7{:03x}-8000-000000000001",
        (ms >> 16) as u32,
        (ms & 0xffff) as u16,
        seq & 0x0fff
    );
    EventId::parse(&hex).unwrap()
}

pub(super) fn alice_actor() -> ActorMeta {
    ActorMeta {
        name: "alice".to_owned(),
        agent: None,
        thread: None,
        project: None,
    }
}

pub(super) fn wait_thread_cursor(
    work: &Path,
    home: &Path,
    tid: &str,
    cursor_path: &Path,
    timeout: &str,
) -> beadroll_test_support::Run {
    crate::sandbox()
        .cmd([
            "board",
            "wait",
            "--thread",
            tid,
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            timeout,
            "--as",
            "georg",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run_json()
}

fn wait_inbox_cursor(
    work: &Path,
    home: &Path,
    cursor_path: &Path,
    timeout: &str,
) -> beadroll_test_support::Run {
    crate::sandbox()
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            timeout,
            "--as",
            "georg",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run_json()
}

fn status_event(
    id: EventId,
    replica: ReplicaId,
    dep: EventId,
    thread_uid: EventId,
    status: ThreadStatus,
) -> BoardEvent {
    BoardEvent {
        id,
        replica,
        deps: vec![dep],
        actor: alice_actor(),
        op: BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason: None,
        },
    }
}

#[test]
fn board_wait_clock_skewed_register_diamond_advances_once_without_repeating() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-clock-skew-diamond");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("diamond-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = board_dir(&env.work, &env.home, "alpha");

    // Seed cursor file with W_old (ts 15: resolved).
    let rep_a = ReplicaId::parse("aaaaaaaa").unwrap();
    let rep_b = ReplicaId::parse("bbbbbbbb").unwrap();
    let w_old = fixed_event_id(1_700_000_015_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_a,
        &[status_event(
            w_old,
            rep_a,
            thread_uid,
            thread_uid,
            ThreadStatus::Resolved,
        )],
    );
    let seeded = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "1s");
    assert_eq!(code(&seeded), "TIMEOUT", "{seeded:?}");
    assert!(cursor_path.exists());

    // Now S (ts 5 < 10 < 15, depends on W_old) supersedes W_old while concurrent W_new (ts 10)
    // becomes the new register winner (archived) with W_new < W_old.
    let s_id = fixed_event_id(1_700_000_005_000, 1);
    let w_new = fixed_event_id(1_700_000_010_000, 1);
    append_raw_events(
        &env.home,
        &dir,
        rep_a,
        &[status_event(
            s_id,
            rep_a,
            w_old,
            thread_uid,
            ThreadStatus::Open,
        )],
    );
    append_raw_events(
        &env.home,
        &dir,
        rep_b,
        &[status_event(
            w_new,
            rep_b,
            thread_uid,
            thread_uid,
            ThreadStatus::Archived,
        )],
    );

    let batch = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "5s");
    assert!(batch.returncode() == 0, "{batch:?}");
    let doc: Json = parse_json(&batch.stdout).unwrap();
    let events = doc["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["type"].as_str(), Some("status"));
    assert_eq!(events[0]["status"].as_str(), Some("archived"));

    let after = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "1s");
    assert_eq!(
        code(&after),
        "TIMEOUT",
        "clock-skewed register winner must not repeat on subsequent polls: {after:?}"
    );
}

pub(super) fn spawn_paused_thread_wait(
    work: &Path,
    home: &Path,
    tid: &str,
    cursor_path: &Path,
    gate: &Path,
) -> std::process::Child {
    crate::sandbox()
        .cmd([
            "board",
            "wait",
            "--thread",
            tid,
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(cursor_path),
            "--timeout",
            "15s",
            "--as",
            "georg",
            "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .env(
            "BEAD_FAILPOINTS",
            format!(
                "wait.cursor.before-persist=pause-until({})",
                path_text(gate)
            ),
        )
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn board_wait_cursor_file_preserves_subsequent_retraction_after_restore_before_persist() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-restore-retract-race");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("retract-race-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let rep = reply_msg(&env.work, &env.home, "alpha", &tid, "reply", "bob");
    let rep_id = rep["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "r1", "--board", "alpha", "--as", "bob",
        ],
    );
    assert_eq!(
        code(&wait_thread_cursor(
            &env.work,
            &env.home,
            &tid,
            &cursor_path,
            "1s"
        )),
        "TIMEOUT"
    );

    // Restore reply (U1), deliver restore in single-batch wait, pause right before persist.
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "--undo", "--board", "alpha", "--as", "bob",
        ],
    );
    let gate = root.join("restore-persist-gate");
    let gate_ready = root.join("restore-persist-gate.ready");
    let gate_go = root.join("restore-persist-gate.go");
    let child = spawn_paused_thread_wait(&env.work, &env.home, &tid, &cursor_path, &gate);

    within(Duration::from_secs(10), || gate_ready.exists());
    // Re-retract (R2) BEFORE watcher finishes persisting U1.
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &rep_id, "r2", "--board", "alpha", "--as", "bob",
        ],
    );
    std::fs::write(&gate_go, b"").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first: Json = parse_json(&String::from_utf8(out.stdout).unwrap()).unwrap();
    assert_eq!(
        first["events"][0]["type"].as_str(),
        Some("restore"),
        "{first:?}"
    );

    // Restarting must deliver the subsequent R2 retraction (never swallowed!).
    let next = wait_thread_cursor(&env.work, &env.home, &tid, &cursor_path, "5s");
    assert_eq!(next.returncode(), 0, "{next:?}");
    let next_doc: Json = parse_json(&next.stdout).unwrap();
    assert_eq!(
        next_doc["events"][0]["type"].as_str(),
        Some("retract"),
        "{next_doc:?}"
    );
    assert_eq!(
        next_doc["events"][0]["reason"].as_str(),
        Some("r2"),
        "{next_doc:?}"
    );
}

#[test]
fn inbox_and_private_wait_deliver_an_ask_hidden_by_a_later_retracted_reply() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("wait-hidden-ask");
    let env = init_board(&root, "alpha", "alp");
    let cursor = root.join("cursor.json");
    let run = |args: &[&str]| run_cmd(&env.work, &env.home, args);
    let wait = || wait_inbox_cursor(&env.work, &env.home, &cursor, "2s").assert_json();
    let inbox = || run(&["board", "inbox", "--as", "georg", "--local"]);
    let opened = run(&["board", "post", "eng", "review", "--as", "bob", "--offline"]);
    let tid = opened["id"].as_str().unwrap();
    run(&["board", "ask", tid, "georg", "--as", "bob", "--offline"]);
    let reply = run(&[
        "board",
        "reply",
        tid,
        "done",
        "--clear-awaiting",
        "--as",
        "bob",
        "--offline",
    ]);
    assert_eq!(wait()["count"].as_i64(), Some(2));
    assert_eq!(inbox()["delivered"].as_i64(), Some(2));

    let mid = reply["id"].as_str().unwrap();
    run(&["board", "retract", mid, "--as", "bob", "--offline"]);
    let resumed = wait();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["type"].as_str(), Some("await"));
    let delivered = inbox();
    assert_eq!(delivered["delivered"].as_i64(), Some(1));
    assert_eq!(delivered["items"][0]["type"].as_str(), Some("await_added"));
    assert_eq!(inbox()["delivered"].as_i64(), Some(0));
}

#[test]
fn board_wait_single_batch_inbox_clears_retracted_owned_reply_on_restore_for_later_retract() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-owned-restore-retract");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("owned-restore-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "open", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let own = reply_msg(&env.work, &env.home, "alpha", &tid, "my reply", "georg");
    let own_id = own["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--board", "alpha", "--as", "georg"],
    );

    // Retract own reply and seed cursor file, then undo and run single-batch `--inbox`.
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &own_id, "first", "--board", "alpha", "--as", "georg",
        ],
    );
    assert_eq!(
        code(&wait_inbox_cursor(&env.work, &env.home, &cursor_path, "1s")),
        "TIMEOUT"
    );
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &own_id, "--undo", "--board", "alpha", "--as", "georg",
        ],
    );
    assert_eq!(
        code(&wait_inbox_cursor(&env.work, &env.home, &cursor_path, "1s")),
        "TIMEOUT"
    );

    // Retract own reply a second time: `--stream` resume MUST observe `retract`!
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "retract", &own_id, "second", "--board", "alpha", "--as", "georg",
        ],
    );
    let cmd = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "15s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command();
    let child = StreamChild::spawn(cmd);
    let ev = child.next_json(Duration::from_secs(10));
    assert_eq!(ev["type"].as_str(), Some("retract"), "{ev:?}");
    assert_eq!(ev["id"].as_str(), Some(own_id.as_str()), "{ev:?}");
    assert_eq!(ev["reason"].as_str(), Some("second"), "{ev:?}");
    child.send_signal(Signal::INT);
    let (status, _) = child.wait_exit(Duration::from_secs(10));
    assert_eq!(status.code(), Some(130));
}
