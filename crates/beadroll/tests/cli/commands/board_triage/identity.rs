use std::fs;
use std::path::Path;

use beadroll_test_support::{Gate, Machine, wait_until};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

use super::actions::{paused_snooze, pinned_triage};
use super::queue::routine;
use super::*;

fn set_project(config: &Path, project: &str) {
    fs::write(
        config,
        format!(r#"{{"workspace":"team","project":"{project}"}}"#),
    )
    .unwrap();
}

fn paused_ack(
    cli: &BoardCli<'_>,
    machine: &Machine,
    gate: &Gate,
    project: Option<&str>,
) -> Terminal {
    let mut cmd = pinned_triage(cli, machine, &gate.at("board.after-required-pull"));
    cmd.env_remove("BEAD_PROJECT");
    if let Some(value) = project {
        cmd.env("BEAD_PROJECT", value);
    }
    let mut tty = Terminal::start(cmd, None);
    tty.until(MENU);
    tty.send("ack\n");
    tty.until(CONFIRM);
    tty.send("yes\n");
    wait_until("ack refresh", LIMIT, || gate.ready().exists());
    tty
}

fn assert_unchanged(cli: &BoardCli<'_>, id: &str, remote: &Path, tip: &str) {
    assert_eq!(remote_ref_oid(remote), tip);
    assert_eq!(count(cli, id), 1);
    let dir = store_dir_for(&cli.home, "ops");
    assert!(!dir.join(layout::BOARD_SNOOZES).exists());
    assert!(cursor_entries(&dir).is_empty());
}

#[test]
fn ack_rechecks_the_checkout_project_after_the_required_pull() {
    let (sandbox, machine) = crate::fresh_this_build_machine("reviewer");
    let nested = machine.checkout().join("nested");
    fs::create_dir(&nested).unwrap();
    let cli = BoardCli::new(&sandbox, nested, machine.home());
    let config = machine.checkout().join(".beadroll.json");
    set_project(&config, "before");
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let tip = remote_ref_oid(&remote);

    for (name, project) in [("checkout", None), ("invalid-override", Some("---"))] {
        set_project(&config, "before");
        let gate = Gate::new(&sandbox, name);
        let mut tty = paused_ack(&cli, &machine, &gate, project);
        set_project(&config, "after");
        gate.open();
        tty.until("no longer matches");
        tty.exit(1);
        assert_unchanged(&cli, &id, &remote, &tip);
    }
}

#[test]
fn ack_ignores_checkout_edits_when_the_environment_selects_the_project() {
    let (sandbox, machine) = crate::fresh_this_build_machine("reviewer");
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let config = machine.checkout().join(".beadroll.json");
    set_project(&config, "before");
    cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);

    let gate = Gate::new(&sandbox, "overridden");
    let mut tty = paused_ack(&cli, &machine, &gate, Some("Fixed project"));
    set_project(&config, "after");
    gate.open();
    tty.until("Review complete.");
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &id, "--local"]);
    assert_eq!(
        read["thread"]["messages"][1]["project"].as_str(),
        Some("fixed-project")
    );
}

#[test]
fn snooze_rechecks_an_edited_or_new_project_after_waiting_for_the_store_lock() {
    let (sandbox, machine) = crate::fresh_this_build_machine("reviewer");
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let config = machine.checkout().join(".beadroll.json");
    set_project(&config, "before");
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let tip = remote_ref_oid(&remote);
    let store = BoardStore::open_alias(detached_settings(&cli.home, &cli.work), "ops").unwrap();

    for name in ["edited", "created"] {
        if name == "created" {
            fs::remove_file(&config).unwrap();
        }
        let gate = Gate::new(&sandbox, name);
        let mut tty = paused_snooze(&cli, &machine, &gate, "snooze.before-lock");
        let lock = store.lock_ws(Deadline::Never, None).unwrap();
        gate.open();
        // The registry lock is acquired after the identity probe and before the store lock.
        wait_until("snooze holding the registry lock", LIMIT, || {
            let registry = File::open(cli.store_path(layout::BOARD_REGISTRY_LOCK)).unwrap();
            flock(&registry, FlockOperation::NonBlockingLockExclusive) == Err(Errno::AGAIN)
        });
        set_project(&config, "after");
        drop(lock);
        tty.until("no longer matches");
        tty.exit(1);
        assert_unchanged(&cli, &id, &remote, &tip);
    }
}

#[test]
fn ack_checks_the_same_project_used_to_derive_the_write_identity() {
    let (sandbox, machine) = crate::fresh_this_build_machine("reviewer");
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let config = machine.checkout().join(".beadroll.json");
    set_project(&config, "reviewed");
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let id = routine(&cli);
    let tip = remote_ref_oid(&remote);

    let opening = Gate::new(&sandbox, "open-for-ack");
    let pulled = Gate::new(&sandbox, "pulled-for-ack");
    let points = format!(
        "{};{}",
        opening.at("board.before-open@nth(2)"),
        pulled.at("board.after-required-pull")
    );
    let mut cmd = pinned_triage(&cli, &machine, &points);
    cmd.env_remove("BEAD_PROJECT");
    let mut tty = Terminal::start(cmd, None);
    tty.until(MENU);
    tty.send("ack\n");
    tty.until(CONFIRM);
    set_project(&config, "other");
    tty.send("yes\n");
    wait_until("opening the board for ack", LIMIT, || {
        opening.ready().exists()
    });
    set_project(&config, "reviewed");
    opening.open();
    wait_until("ack refresh", LIMIT, || pulled.ready().exists());
    set_project(&config, "other");
    pulled.open();
    tty.until("no longer matches");
    tty.exit(1);
    assert_unchanged(&cli, &id, &remote, &tip);
}

#[test]
fn snoozing_one_request_does_not_pin_the_checkout_for_the_next_reply() {
    let sandbox = crate::sandbox();
    let [machine] = sandbox.machines(["reviewer"]);
    let nested = machine.checkout().join("nested");
    fs::create_dir(&nested).unwrap();
    let cli = BoardCli::new(&sandbox, nested, machine.home());
    set_project(&machine.checkout().join(".beadroll.json"), "outer");
    let remote = cli.init_named_board(sandbox.root(), "board", "ops", "msg");
    let ids = [routine(&cli), routine(&cli)];
    let tip = remote_ref_oid(&remote);

    let mut cmd = triage(&cli, &[]);
    cmd.env_remove("BEAD_PROJECT");
    let mut tty = Terminal::start(cmd, None);
    assert!(tty.until(MENU).contains("Request 1 of 2"));
    tty.send("snooze 30m\n");
    let second = tty.until(MENU);
    assert!(
        second.contains("Snoozed") && second.contains("Request 2 of 2"),
        "{second:?}"
    );
    beadroll_test_support::git(["init", "-q", "-b", "main"], Some(&cli.work));
    set_project(&cli.work.join(".beadroll.json"), "inner");
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("Reviewed\n");
    tty.until(CONFIRM);
    tty.send("yes\n");
    tty.until("no longer matches");
    tty.exit(1);
    assert_eq!(remote_ref_oid(&remote), tip);
    for id in ids {
        assert_eq!(count(&cli, &id), 1);
    }
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn each_board_rechecks_the_project_behind_a_cached_agent_handle() {
    let sandbox = crate::sandbox();
    let [machine] = sandbox.machines(["reviewer"]);
    let cli = BoardCli::new(&sandbox, machine.checkout(), machine.home());
    let slug = "a".repeat(beadroll_store::MAX_HANDLE_BYTES - "codex-".len());
    let handle = format!("codex-{slug}");
    set_project(&cli.work.join(".beadroll.json"), &format!("{slug}-project"));
    for alias in ["ops", "other"] {
        cli.init_named_board(sandbox.root(), alias, alias, "msg");
        cli.expect_json([
            "board", "post", "notes", "Review", "--as", "alice", "--board", alias, "--ask", &handle,
        ]);
    }

    let mut cmd = cli
        .cmd(["board", "triage", "--all-boards", "--color=never"])
        .command();
    cmd.env_remove("BEAD_PROJECT")
        .env_remove("BEAD_ACTOR")
        .env("BEAD_AGENT", "codex");
    let mut tty = Terminal::start(cmd, None);
    let mut screen = tty.until(MENU);
    for next in [MENU, "Review complete."] {
        assert!(screen.contains("snooze 30m"), "{screen:?}");
        tty.send("snooze 30m\n");
        screen = tty.until(next);
        assert!(screen.contains("Snoozed"), "{screen:?}");
    }
    tty.exit(0);
}
