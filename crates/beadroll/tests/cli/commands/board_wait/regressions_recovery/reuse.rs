use super::*;

fn burst<'s>(sandbox: &'s Sandbox) -> (BoardEnv<'s>, PathBuf) {
    let root = sandbox.root().join("burst");
    let env = init_board(sandbox, &root, "alpha", "alp");
    let post = env.post_msg("alpha", "eng", "open", "alice");
    for body in ["second", "third"] {
        env.reply_msg("alpha", post["id"].as_str().unwrap(), body, "alice");
    }
    (env, root.join("watch.json"))
}

#[test]
fn streamed_receipts_reuse_one_cold_replay_while_the_segments_are_unchanged() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor) = burst(&sandbox);
    let store = env.home.join(".boards").join(env.board_dir("alpha"));
    let cache = store.join(layout::BOARD_PROJECTION);
    if cache.exists() {
        std::fs::remove_file(&cache).unwrap();
    }
    let stream = inbox_stream(&machine, &env, &cursor, "1s")
        .failpoints("journal.before-read@nth(2)=exit(89)")
        .run_json();
    assert_eq!(code(&stream), "TIMEOUT", "{stream:?}");
    let rows: Vec<Json> = stream
        .stdout
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    let bodies: Vec<_> = rows
        .iter()
        .map(|row| row["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["open", "second", "third"]);
    assert!(!cache.exists());
    assert_eq!(code(&wait_inbox_cursor(&env, &cursor, "300ms")), "TIMEOUT");
}

#[test]
fn replacing_a_cursor_between_flushed_lines_revalidates_its_caller_before_writing() {
    check_changed_caller(|cursor, other| {
        let tmp = cursor.with_extension("other");
        std::fs::write(&tmp, other).unwrap();
        std::fs::rename(tmp, cursor).unwrap();
    });
}

#[test]
fn a_same_length_cursor_edit_in_place_revalidates_its_caller_between_receipts() {
    check_changed_caller(|cursor, other| std::fs::write(cursor, other).unwrap());
}

fn check_changed_caller(replace: impl FnOnce(&Path, &str)) {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let (env, cursor) = burst(&sandbox);
    let command = machine
        .cmd(inbox_args(&cursor, "8s").chain(["--stream", "--json"]))
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home);
    let gate = beadroll_test_support::Gate::new(&sandbox, "replace-cursor");
    let (run, replacement) = gate.run_at("wait.cursor.before-persist@nth(2)", command, || {
        let saved = std::fs::read_to_string(&cursor).unwrap();
        let other = saved.replace("georg", "carol");
        assert_ne!(other, saved);
        assert_eq!(other.len(), saved.len());
        replace(&cursor, &other);
        other
    });
    assert_eq!(code(&run), "VALIDATION", "{run:?}");
    assert!(run.stderr.contains("bound to caller"), "{run:?}");
    assert_eq!(run.stdout.lines().count(), 2);
    assert_eq!(std::fs::read_to_string(cursor).unwrap(), replacement);
}

#[test]
fn interleaved_stream_receipts_refresh_changed_sources_once_for_each_board() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watcher");
    let root = sandbox.root().join("interleaved");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    env.init_peer(&root, "beta", "bet");
    let order = ["alpha", "beta", "alpha", "beta"];
    for (minutes, alias) in (1..=4).rev().zip(order) {
        machine
            .cmd([
                "board",
                "post",
                "eng",
                alias,
                "--board",
                alias,
                "--as",
                "alice",
                "--offline",
            ])
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .failpoints(&format!("clock@always=offset(-{minutes}m)"))
            .expect_json();
    }
    let segments = ["alpha", "beta"].map(|alias| {
        let dir = env.board_dir(alias);
        let store = env.home.join(".boards").join(&dir);
        let cache = store.join(layout::BOARD_PROJECTION);
        if cache.exists() {
            std::fs::remove_file(cache).unwrap();
        }
        store
            .join("events")
            .join(board_replica(&env.home, &dir).as_str())
            .join("000001.jsonl")
    });
    let gate = beadroll_test_support::Gate::new(&sandbox, "refresh-segments");
    let command = machine
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--stream",
            "--json",
            "--local",
            "--interval",
            "5s",
            "--timeout",
            "2s",
            "--as",
            "georg",
            "--cursor-file",
            path_text(&root.join("watch.json")),
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .failpoints(&format!(
            "{};journal.before-read@nth(5)=exit(89)",
            gate.at("wait.cursor.before-persist")
        ));
    let (stream, ()) = gate.run_paused(command, || {
        for segment in segments {
            let tmp = segment.with_extension("other");
            std::fs::copy(&segment, &tmp).unwrap();
            std::fs::rename(tmp, segment).unwrap();
        }
    });
    assert_ne!(
        stream.returncode(),
        89,
        "unexpected extra replay: {stream:?}"
    );
    assert_eq!(code(&stream), "TIMEOUT", "{stream:?}");
    let boards: Vec<_> = stream
        .stdout
        .lines()
        .map(|line| {
            parse_json(line).unwrap()["board"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(boards, order);
}
