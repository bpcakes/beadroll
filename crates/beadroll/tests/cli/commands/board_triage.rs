mod actions;
mod cancellation;
mod identity;
mod interrupt_snooze;
mod paging;
mod queue;
mod review;

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::process::Command;
use std::time::Duration;

use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
use beadroll_git::Deadline;
use beadroll_store::{BoardStore, append_board_events_locked, layout, uuid7_at_millis};
use beadroll_test_support::{Json, executable, exited_within, json_id, within};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{FdFlags, fcntl_setfd};

use super::board_fixture::{BoardCli, ReapOnDrop, detached_settings, remote_ref_oid};
use super::board_hook::{cursor_entries, store_dir_for};
use super::fixtures::make_pty_pair;

const LIMIT: Duration = Duration::from_secs(12);
const MENU: &str = "Action > ";
const MORE: &str = "More > ";
const CONFIRM: &str = "Type yes > ";

struct Terminal {
    master: File,
    child: ReapOnDrop,
}

fn pair() -> (File, File) {
    let (master, path) = make_pty_pair();
    let master = File::from(master);
    fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
    fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    (master, slave)
}

fn triage(cli: &BoardCli<'_>, args: &[&str]) -> Command {
    cli.cmd(
        ["board", "triage", "--color=never", "--as", "bob"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .env("COLUMNS", "80")
    .command()
}

impl Terminal {
    fn start(cmd: Command, stdout: Option<File>) -> Self {
        Self::with_pty(cmd, stdout, pair())
    }

    fn with_pty(mut cmd: Command, stdout: Option<File>, (master, slave): (File, File)) -> Self {
        cmd.stdin(slave.try_clone().unwrap())
            .stdout(stdout.unwrap_or_else(|| slave.try_clone().unwrap()))
            .stderr(slave);
        Self {
            master,
            child: ReapOnDrop::new(cmd.spawn().unwrap()),
        }
    }

    fn send(&mut self, input: &str) {
        self.master.write_all(input.as_bytes()).unwrap();
    }

    fn until(&mut self, expected: &str) -> String {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        let found = within(LIMIT, || {
            match self.master.read(&mut buf) {
                Ok(0) => return true,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => return false,
                Err(err) if err.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => {
                    return true;
                }
                Err(err) => panic!("read failed: {err}"),
            }
            if expected != MORE && bytes.ends_with(MORE.as_bytes()) {
                self.send("\n");
            }
            bytes
                .windows(expected.len())
                .any(|s| s == expected.as_bytes())
        });
        let text = String::from_utf8_lossy(&bytes).replace('\r', "");
        assert!(
            found && text.contains(expected),
            "expected {expected:?} in {text:?}"
        );
        text
    }

    fn exit(mut self, code: i32) {
        let status = exited_within(self.child.as_mut(), LIMIT).expect("triage exited");
        assert_eq!(status.code(), Some(code));
    }
}

fn question(cli: &BoardCli<'_>) -> String {
    json_id(&cli.expect_json([
        "board",
        "post",
        "release",
        "Ship today?",
        "--as",
        "alice",
        "--ask",
        "bob",
        "--option",
        "ship=Send now",
        "--option",
        "hold=Wait for QA",
        "--recommend",
        "hold",
    ]))
}

fn count(cli: &BoardCli<'_>, tid: &str) -> i64 {
    cli.expect_json(["board", "read", tid, "--local"])["thread"]["total_messages"]
        .as_i64()
        .unwrap()
}

#[test]
fn noninteractive_triage_points_scripts_to_pending_and_read_before_board_selection() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let json = cli.cmd(["board", "triage"]).run_json();
    json.assert_exit(2).assert_error_code("USAGE");
    for run in [json, cli.run(["board", "triage"])] {
        run.assert_exit(2);
        assert!(run.stdout.is_empty());
        assert!(run.stderr.contains("bead board pending --json"), "{run:?}");
        assert!(
            run.stderr.contains("bead board read --thread ID --json"),
            "{run:?}"
        );
    }
    let help = cli.run(["board", "triage", "--help"]);
    for flag in ["--board", "--all-boards", "--as", "--kind", "--local"] {
        assert!(help.assert_ok().stdout.contains(flag));
    }
    cli.run(["board", "triage", "--kind", "--local"])
        .assert_exit(2);
    cli.run(["board", "triage", "--all-boards", "--board", "ops"])
        .assert_exit(2);
}

#[test]
fn choices_require_fresh_confirmation_and_name_the_board_author_and_effect() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    let text = tty.until(MENU);
    for expected in [
        "1. [ship] Send now",
        "2. [hold, recommended] Wait for QA",
        "Requested by alice",
    ] {
        assert!(text.contains(expected), "{text:?}");
    }
    tty.send("\n");
    tty.until(MENU);
    tty.send("1\nyes\n");
    let confirm = tty.until(CONFIRM);
    for expected in [
        "[ops]",
        &tid,
        "as bob",
        "Proposed choice [ship] Send now",
        "answers alice",
    ] {
        assert!(confirm.contains(expected), "{confirm:?}");
    }
    tty.send("\n");
    tty.until(MENU);
    assert_eq!(count(&cli, &tid), 1);
    tty.send("choose ship\n");
    tty.until(CONFIRM);
    tty.send("yes\n");
    let result = tty.until("Review complete.");
    assert!(result.contains("publication confirmed"), "{result:?}");
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &tid, "--local"]);
    assert_eq!(
        read["thread"]["messages"][1]["choice"]["key"],
        Json::from("ship")
    );
    assert_eq!(read["thread"]["awaiting"], Json::from(vec!["alice"]));
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
    let cmd = cli
        .cmd([
            "board",
            "triage",
            "--as",
            "alice",
            "--local",
            "--color=never",
        ])
        .command();
    let mut tty = Terminal::start(cmd, None);
    let text = tty.until(MENU);
    assert!(
        text.contains("Returned by bob") && text.contains("Choice [ship]"),
        "{text:?}"
    );
    tty.send("q\n");
    tty.exit(0);
}

#[test]
fn pages_preserve_graphemes_escape_controls_and_show_full_requests_and_thread() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = json_id(&cli.expect_json(["board", "post", "qa", "Root context", "--as", "alice"]));
    let body = format!(
        "{}\n123456789012345👨‍👩‍👧‍👦\n\x1b[31m\u{202e}\nEnd of request",
        "界".repeat(240)
    );
    cli.expect_json([
        "board", "reply", &tid, &body, "--ask", "bob", "--as", "dana",
    ]);
    cli.expect_json(["board", "ask", &tid, "bob", "--as", "alice"]);
    cli.expect_json(["board", "reply", &tid, "Other context", "--as", "chris"]);
    let tip = remote_ref_oid(&remote);
    let mut cmd = triage(&cli, &["--local"]);
    cmd.env("COLUMNS", "20");
    let mut tty = Terminal::start(cmd, None);
    let text = tty.until(MENU);
    assert!(text.contains("More > "), "{text:?}");
    assert!(!text.contains(['\x1b', '\u{202e}']));
    assert_eq!(text.matches('界').count(), 240);
    assert!(text.contains("👨‍👩‍👧‍👦"));
    assert!(
        text.lines()
            .all(|line| unicode_width::UnicodeWidthStr::width(line) <= 20),
        "{text:?}"
    );
    let joined = text.replace('\n', "");
    for expected in [
        "Root context",
        "Requested by dana",
        "Standalone ask by alice",
        "👨‍👩‍👧‍👦",
        r"\x1b[31m\u202e",
        "End of request",
        "Local review only",
    ] {
        assert!(joined.contains(expected), "{joined:?}");
    }
    assert!(!joined.contains("Other context"));
    tty.send("thread\n");
    assert!(tty.until(MENU).contains("Other context"));
    for input in ["1\n", "reply\n", "yes\n"] {
        tty.send(input);
        tty.until(MENU);
    }
    tty.send("s\n");
    tty.exit(0);
    assert_eq!(remote_ref_oid(&remote), tip);
    assert_eq!(count(&cli, &tid), 3);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn ordinary_replies_target_the_ask_and_explain_unconfirmed_publication_once() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let remote = cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = json_id(&cli.expect_json(["board", "post", "qa", "Root context", "--as", "alice"]));
    let ask = cli.expect_json([
        "board",
        "reply",
        &tid,
        "Would you check?",
        "--ask",
        "bob",
        "--as",
        "dana",
    ]);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    tty.until(MENU);
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("Checked the change\n");
    let review = tty.until(CONFIRM);
    assert!(
        review.contains("Proposed reply  Checked the change") && review.contains("answers dana")
    );
    executable(remote.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n");
    tty.send("yes\n");
    let result = tty.until("publication unconfirmed");
    assert_eq!(
        result.matches("bead board sync --board ops").count(),
        1,
        "{result:?}"
    );
    tty.exit(0);
    let read = cli.expect_json(["board", "read", &tid, "--local"]);
    let reply = &read["thread"]["messages"][2];
    assert_eq!(reply["body"].as_str(), Some("Checked the change"));
    assert_eq!(reply["reply_to_uid"], ask["uid"]);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn filtering_and_refresh_keep_identical_thread_ids_scoped_to_their_boards() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    let uid = uuid7_at_millis(1_770_000_000_000);
    for alias in ["alpha", "beta"] {
        cli.init_named_board(sandbox.root(), alias, alias, "msg");
        let store = BoardStore::open_alias(detached_settings(&cli.home, &cli.work), alias).unwrap();
        let lock = store.lock_ws(Deadline::Never, None).unwrap();
        let event = BoardEvent {
            id: uid,
            replica: lock.binding().replica,
            deps: vec![],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadOpen {
                channel: "release".into(),
                kind: "approval".into(),
                awaiting: vec!["bob".into()],
                body: format!("{alias} request"),
            },
        };
        append_board_events_locked(&lock, &[encode_board_event(&event).unwrap()]).unwrap();
        drop(lock);
        cli.expect_json(["board", "sync", "--board", alias]);
    }
    cli.init_named_board(sandbox.root(), "broken", "broken", "msg");
    std::fs::write(
        store_dir_for(&cli.home, "broken").join(layout::BOARD_BINDING),
        b"bad",
    )
    .unwrap();
    let mut tty = Terminal::start(
        triage(&cli, &["--all-boards", "--kind", "approval,blocker"]),
        None,
    );
    let first = tty.until(MENU);
    assert!(
        first.contains("skipping board broken") && first.contains("[alpha]"),
        "{first:?}"
    );
    cli.expect_json([
        "board",
        "post",
        "urgent",
        "New blocker",
        "--board",
        "alpha",
        "--kind",
        "blocker",
        "--ask",
        "bob",
        "--as",
        "dana",
    ]);
    cli.expect_json([
        "board",
        "post",
        "urgent",
        "Excluded FYI",
        "--board",
        "beta",
        "--ask",
        "bob",
        "--as",
        "dana",
    ]);
    tty.send("refresh\n");
    let refreshed = tty.until(MENU);
    assert!(
        refreshed.contains("New blocker") && refreshed.contains("Request 1 of 3"),
        "{refreshed:?}"
    );
    tty.send("s\n");
    assert!(tty.until(MENU).contains("[alpha]"));
    tty.send("skip\n");
    assert!(tty.until(MENU).contains("[beta]"));
    tty.send("reply\n");
    tty.until("Reply > ");
    tty.send("Ship beta\n");
    let confirm = tty.until(CONFIRM);
    assert!(confirm.contains("[beta]") && confirm.contains("Ship beta"));
    tty.send("yes\n");
    tty.until("Review complete.");
    tty.exit(0);
    for (alias, expected) in [("alpha", 1), ("beta", 2)] {
        let read = cli.expect_json([
            "board",
            "read",
            "--thread",
            &uid.to_string(),
            "--board",
            alias,
            "--local",
        ]);
        assert_eq!(read["thread"]["total_messages"].as_i64(), Some(expected));
        assert!(cursor_entries(&store_dir_for(&cli.home, alias)).is_empty());
    }
}

#[test]
fn unavailable_remotes_and_overlapping_requests_allow_review_only() {
    let (sandbox, machine) = crate::fresh_this_build_machine("board");
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let stale = cli
        .pinned(
            &machine,
            ["board", "triage", "--as", "bob", "--color=never"],
        )
        .failpoints("fetch.result=error(REMOTE_UNREACHABLE)")
        .command();
    let mut tty = Terminal::start(stale, None);
    assert!(tty.until(MENU).contains("Cached review only"));
    tty.send("1\n");
    tty.until(MENU);
    tty.send("q\n");
    tty.exit(0);
    cli.expect_json([
        "board",
        "reply",
        &tid,
        "Second request",
        "--as",
        "dana",
        "--ask",
        "bob",
    ]);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    let text = tty.until(MENU);
    for expected in [
        "Ship today?",
        "Second request",
        "could answer several requests",
    ] {
        assert!(text.contains(expected), "{text:?}");
    }
    tty.send("choose hold\n");
    tty.until(MENU);
    tty.send("skip\n");
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 2);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}
