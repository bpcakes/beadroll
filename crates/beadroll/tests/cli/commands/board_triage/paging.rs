use rustix::termios::{tcgetwinsize, tcsetwinsize};

use super::*;

fn resized(cli: &BoardCli<'_>, width: u16, height: u16) -> Terminal {
    let (master, slave) = pair();
    let mut size = tcgetwinsize(&slave).unwrap();
    size.ws_col = width;
    size.ws_row = height;
    tcsetwinsize(&slave, size).unwrap();
    let mut command = triage(cli, &[]);
    command.env("COLUMNS", width.to_string());
    Terminal::with_pty(command, None, (master, slave))
}

#[test]
fn a_prompt_must_leave_at_least_one_visible_row_of_content() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let mut tty = resized(&cli, 47, 3);
    let text = tty.until("needs at least 4 rows");
    assert!(!text.contains(MENU) && !text.contains(MORE), "{text:?}");
    tty.exit(2);

    let mut tty = resized(&cli, 47, 4);
    let page = tty.until(MORE);
    assert!(page.contains("Request 1 of 1"), "{page:?}");
    assert!(page.lines().count() <= 4, "{page:?}");
    tty.send(
        "q
",
    );
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 1);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn the_complete_choice_menu_and_the_last_page_fit_a_narrow_terminal() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let mut tty = resized(&cli, 20, 90);
    let whole = tty.until(MENU);
    assert!(!whole.contains(MORE), "{whole:?}");
    tty.send("q\n");
    tty.exit(0);

    let height = whole.lines().count() - 1;
    let mut tty = resized(&cli, 20, height.try_into().unwrap());
    let first = tty.until(MORE);
    assert!(first.lines().count() <= height, "{first:?}");
    assert!(!first.contains("back"), "{first:?}");
    tty.send("back\n");
    tty.until(MORE);
    tty.send("\n");
    let last = tty.until(MENU);
    assert!(
        last.trim_start_matches('\n').lines().count() <= height,
        "{last:?}"
    );
    assert!(!last.contains(MORE), "{last:?}");
    tty.send("q\n");
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 1);
}

#[test]
fn back_leaves_a_long_discussion_at_the_same_actionable_request() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let tid = question(&cli);
    let discussion = format!("{}End of discussion", "More context\n".repeat(90));
    cli.expect_json(["board", "reply", &tid, &discussion, "--as", "dana"]);
    let mut tty = Terminal::start(triage(&cli, &[]), None);
    tty.until(MENU);
    for command in ["b\n", "back\n"] {
        tty.send("thread\n");
        let page = tty.until(MORE);
        assert!(page.contains("b back"), "{page:?}");
        tty.send(command);
        let resumed = tty.until(MENU);
        assert!(!resumed.contains("End of discussion"), "{resumed:?}");
    }
    tty.send("1\n");
    let confirm = tty.until(CONFIRM);
    assert!(
        confirm.contains(&tid) && confirm.contains("choice [ship]"),
        "{confirm:?}"
    );
    tty.send("\n");
    tty.until(MENU);
    tty.send("q\n");
    tty.exit(0);
    assert_eq!(count(&cli, &tid), 2);
    assert!(cursor_entries(&store_dir_for(&cli.home, "ops")).is_empty());
}

#[test]
fn message_tabs_expand_at_display_cell_stops_without_passing_terminal_controls() {
    let sandbox = crate::sandbox();
    let cli = BoardCli::in_root(&sandbox, sandbox.root());
    cli.init_named_board(sandbox.root(), "remote", "ops", "msg");
    let body = "Review this\n\tfn safe()\n\n界\tb\t\x1b[31m\u{202e}";
    cli.expect_json(["board", "post", "qa", body, "--ask", "bob", "--as", "alice"]);
    let mut tty = Terminal::start(triage(&cli, &["--local"]), None);
    let text = tty.until(MENU);
    assert!(!text.contains(['\t', '\x1b', '\u{202e}']), "{text:?}");
    assert!(
        text.contains("        fn safe()\n    \n    界  b       \\x1b[31m\\u202e"),
        "{text:?}"
    );
    tty.send("q\n");
    tty.exit(0);
}
