use beadroll_test_support::Gate;
use rustix::process::{Signal, kill_process};

use super::actions::paused_snooze;
use super::queue::routine;
use super::*;

#[test]
fn interrupting_before_snooze_rename_keeps_existing_reminders_intact() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let hidden = question(&cli);
    cli.expect_json(["board", "snooze", &hidden, "--as", "bob", "--for", "1h"]);
    let active = routine(&cli);
    let path = store_dir_for(&cli.home, "ops").join(layout::BOARD_SNOOZES);
    let before = std::fs::read(&path).unwrap();
    let gate = Gate::new(&sandbox, "snooze-prepared");
    let tty = paused_snooze(&cli, &machine, &gate, "atomic-flushed:snoozes.json");
    kill_process(tty.child.pid(), Signal::INT).unwrap();
    gate.open();
    tty.exit(130);
    assert_eq!(std::fs::read(path).unwrap(), before);
    let pending = cli.expect_json(["board", "pending", "--local", "--as", "bob"]);
    assert_eq!(pending["count"].as_i64(), Some(1));
    assert_eq!(pending["items"][0]["id"].as_str(), Some(active.as_str()));
}

#[test]
fn interrupting_after_snooze_rename_reports_the_saved_reminder_once() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let gate = Gate::new(&sandbox, "snooze-renamed");
    let mut tty = paused_snooze(&cli, &machine, &gate, "atomic-written:snoozes.json");
    kill_process(tty.child.pid(), Signal::INT).unwrap();
    gate.open();
    let text = tty.until("Triage ended.");
    assert_eq!(
        text.matches(&format!("Snoozed {id} locally for bob"))
            .count(),
        1,
        "{text:?}"
    );
    tty.exit(0);
    let hidden = cli.expect_json(["board", "pending", "--snoozed", "--local", "--as", "bob"]);
    assert_eq!(hidden["count"].as_i64(), Some(1));
    assert_eq!(hidden["items"][0]["id"].as_str(), Some(id.as_str()));
}
