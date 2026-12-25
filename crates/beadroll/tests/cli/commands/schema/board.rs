use beadroll_test_support::{Json, json_find};

#[test]
fn schema_exposes_board_mine_scope_and_reply_expect_read_flags() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-schema-flags");
    std::fs::create_dir(&root).unwrap();
    let state = root.join("state");
    let query = |sub: &str| {
        sandbox
            .cmd(["schema", "board", sub, "--json"])
            .cwd(&root)
            .env("BEAD_HOME", &state)
            .expect_json()
    };

    let inbox_schema = query("inbox");
    assert_eq!(
        json_find(&inbox_schema["commands"][0]["args"], "name", "mine")["default"],
        Json::Bool(false)
    );
    let wait_schema = query("wait");
    assert_eq!(
        json_find(&wait_schema["commands"][0]["args"], "name", "mine")["requires"].as_str(),
        Some("inbox")
    );
    let hook_schema = query("hook");
    for flag in ["mine", "all"] {
        assert_eq!(
            json_find(&hook_schema["commands"][0]["args"], "name", flag)["exclusive"],
            Json::Bool(true)
        );
    }
    let reply_schema = query("reply");
    assert_eq!(
        json_find(&reply_schema["commands"][0]["args"], "name", "expect_read")["default"],
        Json::Bool(false)
    );
    assert!(
        !state.exists(),
        "schema board subcommands must create no state"
    );
}
