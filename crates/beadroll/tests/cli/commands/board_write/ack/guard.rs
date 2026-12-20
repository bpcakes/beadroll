use beadroll_test_support::git;

use super::*;

#[test]
fn a_rebind_after_refresh_cannot_acknowledge_a_request_on_the_new_remote() {
    let (sandbox, machine) = crate::fresh_this_build_machine("ack-rebind");
    let cli = board(&sandbox);
    let id = request(&cli, "bob");
    let original = sandbox.root().join("board.git");
    let mirror = sandbox.root().join("mirror.git");
    git(
        [
            "clone",
            "--mirror",
            path_text(&original),
            path_text(&mirror),
        ],
        Some(sandbox.root()),
    );
    let other = BoardCli::in_root(&sandbox, &sandbox.root().join("peer"));
    other.expect_json(["board", "join", path_text(&mirror), "--alias", "team"]);
    other.expect_json([
        "board", "escalate", &id, "--kind", "approval", "--as", "alice",
    ]);

    let gate = Gate::new(&sandbox, "rebind");
    let (run, _) = gate.run_at(
        "board.after-required-pull",
        cli.pinned(&machine, ["board", "ack", &id, "--as", "bob", "--json"]),
        || cli.expect_json(["board", "rebind", "team", path_text(&mirror)]),
    );
    run.assert_exit(1).assert_error_code("SYNC_CONFLICT");
    assert_eq!(thread(&cli, &id)["total_messages"].as_i64(), Some(1));
    cli.cmd(["board", "ack", &id, "--as", "bob"])
        .run_json()
        .assert_exit(1)
        .assert_error_code("VALIDATION");
    assert_eq!(thread(&cli, &id)["kind"].as_str(), Some("approval"));
    other.expect_json(["board", "sync"]);
    assert_eq!(thread(&other, &id)["total_messages"].as_i64(), Some(1));
}
