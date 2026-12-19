use std::path::Path;
use std::process::Command;

use beadroll_core::json::{self, Format};
use beadroll_test_support::{Json, code, git, parse_json, path_text};

use super::{init_board, post_msg};

fn wait_cursor_cmd(work: &Path, home: &Path, alias: &str, cursor_path: &Path) -> Command {
    crate::sandbox()
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            alias,
            "--local",
            "--cursor-file",
            path_text(cursor_path),
            "--timeout",
            "10s",
            "--as",
            "georg",
            "--json",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .command()
}

#[test]
fn board_wait_cursor_file_rejects_paths_inside_bead_home() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-home-guard");
    let env = init_board(&root, "alpha", "alp");

    let direct_in_home = env.home.join("cursor.json");
    let boards_in_home = env.home.join(".boards").join("cursor.json");
    let f1_subdir = env.home.join("format1-ws");
    std::fs::create_dir_all(&f1_subdir).unwrap();
    let f1_in_home = f1_subdir.join("cursor.json");
    let symlink_escape = root.join("symlink-into-home.json");
    std::os::unix::fs::symlink(&direct_in_home, &symlink_escape).unwrap();

    for bad in [
        &direct_in_home,
        &boards_in_home,
        &f1_in_home,
        &symlink_escape,
    ] {
        let run = sandbox
            .cmd([
                "board",
                "wait",
                "--inbox",
                "--board",
                "alpha",
                "--local",
                "--cursor-file",
                path_text(bad),
                "--timeout",
                "1s",
                "--as",
                "georg",
            ])
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .run_json();
        assert_eq!(
            code(&run),
            "VALIDATION",
            "must reject cursor path inside BEAD_HOME ({}): {run:?}",
            bad.display()
        );
    }
}

#[test]
fn batch_cursor_covers_each_thread_and_keeps_skipped_replies_for_restore() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("batch-coverage");
    let env = init_board(&root, "alpha", "alp");
    let cursor = root.join("cursor.json");
    let run = |args: &[&str]| {
        sandbox
            .cmd(args)
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .expect_json()
    };
    let wait = || {
        run(&[
            "board",
            "wait",
            "--inbox",
            "--local",
            "--as",
            "georg",
            "--cursor-file",
            path_text(&cursor),
            "--timeout",
            "5s",
        ])
    };
    let first = run(&["board", "post", "eng", "one", "--as", "alice", "--offline"]);
    let tid = first["id"].as_str().unwrap();
    let hidden = run(&[
        "board",
        "reply",
        tid,
        "hidden",
        "--as",
        "alice",
        "--offline",
    ]);
    let mid = hidden["id"].as_str().unwrap();
    run(&["board", "retract", mid, "--as", "alice", "--offline"]);
    run(&["board", "ask", tid, "georg", "--as", "alice", "--offline"]);
    run(&["board", "post", "eng", "two", "--as", "bob", "--offline"]);
    run(&["board", "reply", tid, "tail", "--as", "alice", "--offline"]);
    let initial = wait();
    assert_eq!(initial["count"].as_i64(), Some(4), "{initial:?}");

    run(&[
        "board",
        "retract",
        mid,
        "--undo",
        "--as",
        "alice",
        "--offline",
    ]);
    let resumed = wait();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["id"].as_str(), Some(mid));
}

#[test]
fn board_wait_cursor_file_persists_resumes_and_validates_bindings() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-file");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("private-cursor.json");
    let cp = path_text(&cursor_path);
    let run = |args: &[&str]| sandbox.cmd(args).cwd(&env.work).env("BEAD_HOME", &env.home);

    // Seed shared inbox cursor past msg-1, then post msg-2.
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "msg-1 @georg",
        "alice",
    );
    run(&["board", "inbox", "--board", "alpha", "--as", "georg"]).expect_json();
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "msg-2 @georg",
        "alice",
    );

    // First `--inbox --cursor-file` run seeds from shared cursor (skips msg-1, returns msg-2).
    let wait_as = |handle: &str, timeout: &str| {
        run(&[
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            cp,
            "--timeout",
            timeout,
            "--as",
            handle,
        ])
    };
    let batch1 = wait_as("georg", "5s").expect_json();
    assert_eq!(batch1["count"].as_i64(), Some(1), "{batch1:?}");
    assert_eq!(batch1["events"][0]["body"].as_str(), Some("msg-2 @georg"));
    assert!(cursor_path.exists());

    // Caller mismatch and filter mismatch must fail with `VALIDATION`.
    let wrong_caller = wait_as("carol", "1s").run_json();
    assert_eq!(code(&wrong_caller), "VALIDATION", "{wrong_caller:?}");

    let wrong_filter = run(&[
        "board",
        "wait",
        "--channel",
        "eng",
        "--board",
        "alpha",
        "--local",
        "--cursor-file",
        cp,
        "--timeout",
        "1s",
        "--as",
        "georg",
    ])
    .run_json();
    assert_eq!(code(&wrong_filter), "VALIDATION", "{wrong_filter:?}");

    // Resume after posting msg-3: msg-2 is NOT re-emitted, only msg-3 is delivered.
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "msg-3 @georg",
        "alice",
    );
    let batch2 = wait_as("georg", "5s").expect_json();
    assert_eq!(batch2["count"].as_i64(), Some(1), "{batch2:?}");
    assert_eq!(batch2["events"][0]["body"].as_str(), Some("msg-3 @georg"));

    // The header can match while an individual board still belongs to another caller.
    let saved = parse_json(&std::fs::read_to_string(&cursor_path).unwrap()).unwrap();
    let mut file = saved.as_object().unwrap().clone();
    file.insert("caller".to_owned(), Json::from("handle:carol"));
    let changed = json::write(&Json::from(file), Format::COMPACT).unwrap();
    std::fs::write(&cursor_path, &changed).unwrap();
    let mismatch = wait_as("carol", "1s").run_json();
    mismatch.assert_exit(1).assert_error_code("VALIDATION");
    assert_eq!(
        parse_json(&mismatch.stderr).unwrap()["error"]["message"].as_str(),
        Some(r#"--cursor-file board entry caller "handle:georg" does not match "handle:carol""#)
    );
    assert_eq!(std::fs::read_to_string(&cursor_path).unwrap(), changed);
}

#[test]
fn board_wait_cursor_file_concurrent_writers_merge_without_corruption_or_lost_updates() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-concurrent");
    let env = init_board(&root, "alpha", "alp");
    let beta_remote = root.join("beta.git");
    std::fs::create_dir_all(&beta_remote).unwrap();
    git(["init", "--bare"], Some(&beta_remote));
    sandbox
        .cmd([
            "board",
            "init",
            "--remote",
            path_text(&beta_remote),
            "--alias",
            "beta",
            "--prefix",
            "bet",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();

    for i in 0..8 {
        post_msg(
            &env.work,
            &env.home,
            "alpha",
            "eng",
            &format!("alpha-{i} @georg"),
            "alice",
        );
        post_msg(
            &env.work,
            &env.home,
            "beta",
            "ops",
            &format!("beta-{i} @georg"),
            "bob",
        );
    }

    let cursor_path = root.join("shared-concurrent-cursor.json");
    let lock_path = root.join(".shared-concurrent-cursor.json.lock");
    assert!(!lock_path.exists());
    let start = std::sync::Barrier::new(2);
    let mut cmd_a = wait_cursor_cmd(&env.work, &env.home, "alpha", &cursor_path);
    let mut cmd_b = wait_cursor_cmd(&env.work, &env.home, "beta", &cursor_path);
    let (out_a, out_b) = std::thread::scope(|scope| {
        let alpha = scope.spawn(|| {
            start.wait();
            cmd_a.output().unwrap()
        });
        start.wait();
        let beta = cmd_b.output().unwrap();
        (alpha.join().unwrap(), beta)
    });
    assert!(
        out_a.status.success(),
        "alpha failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "beta failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let lock = std::fs::symlink_metadata(&lock_path).unwrap();
    assert!(lock.is_file());
    assert_eq!(std::os::unix::fs::MetadataExt::mode(&lock) & 0o777, 0o600);
    let doc: Json = parse_json(&std::fs::read_to_string(&cursor_path).unwrap()).unwrap();
    assert_eq!(doc["boards"].as_object().unwrap().len(), 2, "{doc:?}");

    let none = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .run_json();
    assert_eq!(
        code(&none),
        "TIMEOUT",
        "both concurrent boards must persist: {none:?}"
    );
}
