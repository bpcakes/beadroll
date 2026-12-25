use beadroll_test_support::Json;

use super::BoardCli;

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
