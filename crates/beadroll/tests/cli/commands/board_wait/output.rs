use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::Stdio;
use std::time::Duration;

use beadroll_test_support::{Gate, exited_within, parse_json};

use super::{ReapOnDrop, inbox_wait, init_board};
use crate::commands::fixtures::make_pty_pair;

#[test]
fn board_wait_stream_documents_machine_output_and_reports_usage_as_json() {
    let sandbox = crate::sandbox();
    let help = sandbox.cmd(["board", "wait", "--stream", "--help"]).run();
    let text = help
        .assert_ok()
        .stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for phrase in [
        "NDJSON on stdout",
        "JSON on stderr even without --json",
        "exits 1 with TIMEOUT",
        "use a channel or pass --channel",
    ] {
        assert!(text.contains(phrase), "{text}");
    }

    for (flag, expected) in [("--unknown", "USAGE"), ("--timeout=0", "VALIDATION")] {
        let run = sandbox.cmd(["board", "wait", "--stream", flag]).run();
        run.assert_error_code(expected);
    }
}

#[test]
fn board_wait_stream_preserves_unicode_and_identifies_an_expired_watch() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("wait-stream-unicode");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let body = "@georg Review 🐈 \u{202e}now";
    env.post_msg("alpha", "general", body, "alice");
    let stream = || {
        env.cmd(inbox_wait(
            "alpha",
            "georg",
            ["--stream", "--local", "--timeout", "500ms"],
        ))
    };
    let pipe = stream().run();
    assert_eq!(pipe.returncode(), 1, "{pipe:?}");
    assert_eq!(pipe.stdout.lines().count(), 1, "{pipe:?}");
    assert!(pipe.stdout.contains(body), "{pipe:?}");
    let message = parse_json(&pipe.stdout).unwrap();
    assert_eq!(message["body"].as_str(), Some(body));
    let error = &parse_json(&pipe.stderr).unwrap()["error"];
    assert_eq!(error["code"].as_str(), Some("TIMEOUT"));
    assert_eq!(error["details"]["reason"].as_str(), Some("wait_timeout"));
    assert!(error["message"].as_str().unwrap().contains("500ms"));
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("next inbox event")
    );

    let (master, path) = make_pty_pair();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap();
    let reader = std::thread::spawn(move || BufReader::new(File::from(master)).lines().next());
    let child = stream()
        .command()
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = ReapOnDrop::new(child);
    let status = exited_within(child.as_mut(), Duration::from_secs(10)).unwrap();
    let mut stderr = String::new();
    child
        .as_mut()
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(parse_json(&stderr).unwrap()["error"], *error);
    let tty = reader.join().unwrap().unwrap().unwrap();
    assert!(tty.is_ascii(), "{tty:?}");
    assert!(tty.contains("\\u202e"), "{tty:?}");
    assert_eq!(parse_json(&tty).unwrap(), message);
}

#[test]
fn board_wait_stream_warnings_and_timeout_share_json_stderr_without_json_flag() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("wait-stream-warnings");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    std::fs::remove_file(env.board_dir("alpha").join("meta.json")).unwrap();
    let run = env
        .cli
        .pinned(
            &machine,
            inbox_wait("alpha", "georg", ["--stream", "--timeout", "1s"]),
        )
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE)")
        .run();
    assert_eq!(run.returncode(), 1, "{run:?}");
    assert!(run.stdout.is_empty(), "{run:?}");
    let docs: Vec<_> = run
        .stderr
        .lines()
        .map(|line| parse_json(line).unwrap())
        .collect();
    assert_eq!(
        docs[0]["warning"]["code"].as_str(),
        Some("REMOTE_UNREACHABLE")
    );
    assert_eq!(
        docs.last().unwrap()["error"]["code"].as_str(),
        Some("TIMEOUT")
    );
}

#[test]
fn board_wait_all_boards_accepts_single_segment_channels_and_disambiguates_thread_ids() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("wait-all-boards-channel");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    env.init_peer(&root, "beta", "bet");
    let cmd = env.cli.pinned(
        &machine,
        [
            "board",
            "wait",
            "--all-boards",
            "general",
            "--local",
            "--as",
            "georg",
            "--interval",
            "50ms",
            "--timeout",
            "10s",
            "--color=always",
        ],
    );
    let gate = Gate::new(&sandbox, "seed-channel");
    let (run, posted) = gate.run_at("wait.after-initial-seed", cmd, || {
        env.post_msg("alpha", "other", "unrelated", "alice");
        env.post_msg("beta", "general", "channel update", "alice")
    });
    let text = &run.assert_ok().stdout;
    assert!(text.starts_with("[message]"), "{text:?}");
    assert!(text.contains("[beta]"), "{text:?}");
    assert!(text.contains("channel update"), "{text:?}");
    assert!(!text.contains("unrelated"), "{text:?}");

    let id = posted["id"].as_str().unwrap();
    let ambiguous = env
        .cmd([
            "board",
            "wait",
            "--all-boards",
            id,
            "--local",
            "--timeout",
            "200ms",
        ])
        .run_json();
    ambiguous.assert_error_code("USAGE");
    assert!(ambiguous.stderr.contains("--channel"), "{ambiguous:?}");

    let channel = env
        .cmd([
            "board",
            "wait",
            "--all-boards",
            "--channel",
            id,
            "--local",
            "--timeout",
            "200ms",
        ])
        .run();
    assert_eq!(channel.returncode(), 1);
    assert!(
        channel
            .stderr
            .contains(&format!("next event in channel {id}")),
        "{channel:?}"
    );
}
