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
