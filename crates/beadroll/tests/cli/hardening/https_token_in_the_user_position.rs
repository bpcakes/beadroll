use std::net::TcpListener;

use beadroll_test_support::{Machine, git, json_member, parse_json};

use crate::commands::fixtures::metas;

const TOKEN: &str = "ghp_G06TESTTOKEN0123";

#[test]
fn token_user_part_is_not_written_to_tracked_config_or_meta() {
    let sandbox = crate::sandbox();
    let shapes = [
        (
            "x-oauth-basic",
            format!("https://{TOKEN}:x-oauth-basic@example.invalid/org/repo.git"),
        ),
        (
            "empty-password",
            format!("https://{TOKEN}:@example.invalid/org/repo.git"),
        ),
    ];
    for (shape, url) in shapes {
        let tracked = Machine::new(&sandbox, &format!("{shape}-tracked"));
        let made = tracked.run([
            "init",
            "--prefix",
            "ex",
            "--tracked",
            "--remote",
            &url,
            "--json",
        ]);
        assert_eq!(made.returncode(), 0, "shape={shape}: {}", made.stderr);
        let config = std::fs::read_to_string(tracked.checkout().join(".beadroll.json")).unwrap();
        assert!(
            !config.contains(TOKEN),
            "shape={shape}: the token is in .beadroll.json, which bead says to commit"
        );
        let plain = Machine::new(&sandbox, &format!("{shape}-meta"));
        let made = plain.run(["init", "--prefix", "ex", "--remote", &url, "--json"]);
        assert_eq!(made.returncode(), 0, "shape={shape}: {}", made.stderr);
        let first = metas(&plain)
            .into_iter()
            .next()
            .expect("a store's meta.json");
        let stored = std::fs::read_to_string(&first).unwrap();
        let meta = parse_json(&stored).unwrap_or_else(|error| panic!("{error}: {stored}"));
        let remote = json_member(&meta, "remote").as_str().expect("a remote");
        assert!(
            !remote.contains(TOKEN),
            "shape={shape}: the token is stored in meta.json"
        );
        let info = plain.run(["info", "--json"]);
        assert_eq!(info.returncode(), 0, "shape={shape}: {}", info.stderr);
        assert!(
            !info.stdout.contains(TOKEN),
            "shape={shape}: {}",
            info.stdout
        );
        let reported = parse_json(&info.stdout).unwrap();
        assert_eq!(
            json_member(&meta, "remote"),
            json_member(&reported, "remote"),
            "shape={shape}: bead stores one remote and uses another"
        );
    }
}

#[test]
fn token_user_part_of_origin_is_not_shown() {
    let port = {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "origin-token");
    let url = format!("http://{TOKEN}:x-oauth-basic@127.0.0.1:{port}/org/repo.git");
    git(
        ["remote", "set-url", "origin", &url],
        Some(machine.checkout()),
    );
    let made = machine.run(["init", "--prefix", "ex", "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let info = machine.run(["info", "--json"]);
    assert_eq!(info.returncode(), 0, "{}", info.stderr);
    let synced = machine
        .cmd(["sync", "--json"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .run();
    assert_ne!(synced.returncode(), 0, "{}", synced.stdout);
    let stored = metas(&machine);
    assert!(!stored.is_empty(), "no store's meta.json to look in");
    let metas: String = (stored.iter())
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let shown = format!("{}{}{}{metas}", info.stdout, synced.stdout, synced.stderr);
    assert!(!shown.contains(TOKEN), "{shown}");
}
