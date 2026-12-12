mod remote_id;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_test_support::{Json, Machine, Run, code, git};

use crate::fixtures::error_document;

#[track_caller]
fn mismatch(run: Run) -> String {
    error_document(&run, "EXPECTATION_MISMATCH");
    run.stderr
}

fn remote_mismatch(machine: &Machine, remote: impl AsRef<OsStr>, expected: &str) -> String {
    mismatch(machine.run([
        OsStr::new("sync"),
        OsStr::new("--json"),
        OsStr::new("--remote"),
        remote.as_ref(),
        OsStr::new("--expect-remote"),
        OsStr::new(expected),
    ]))
}

fn offline_snapshot(machine: &Machine, origin: impl AsRef<OsStr>) -> Json {
    machine.set_origin(origin);
    machine.bead(["init", "--prefix", "ex", "--offline"]);
    let info = machine.bead(["info"]).unwrap();
    let snapshot = machine.bead(["snapshot"]).unwrap();
    assert_eq!(info["remote"], snapshot["remote"]);
    assert_eq!(info["remote_id"], snapshot["remote_id"]);
    snapshot
}

#[test]
fn sync_exchanges_only_through_the_remote_and_ref_it_expects() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex").synced();
    let info = a.bead(["info"]).unwrap();
    let remote = info["remote"].as_str().unwrap().to_owned();
    let ref_name = info["ref"].as_str().unwrap().to_owned();
    a.bead(["create", "made offline", "--offline"]);
    let published = sandbox.remote_journal();
    assert!(published.is_some());

    mismatch(a.run(["sync", "--json", "--expect-remote", "/elsewhere.git"]));
    mismatch(a.run(["sync", "--json", "--expect-ref", "refs/beads/other"]));
    assert_eq!(sandbox.remote_journal(), published);

    let config = a.checkout().join(".beadroll.json");
    std::fs::write(&config, "{\n \"ref\": \"refs/beads/other\"\n}\n").unwrap();
    let moved = mismatch(a.run([
        "sync",
        "--json",
        "--expect-remote",
        &remote,
        "--expect-ref",
        &ref_name,
    ]));
    assert!(moved.contains("refs/beads/other"), "{moved}");
    assert_eq!(sandbox.remote_journal(), published);
    std::fs::remove_file(&config).unwrap();

    let synced = (a.bead([
        "sync",
        "--expect-remote",
        &remote,
        "--expect-ref",
        &ref_name,
    ]))
    .unwrap();
    assert_eq!(synced["remote"], info["remote"]);
    assert_eq!(synced["ref"], info["ref"]);
    assert_eq!(synced["pushed"].as_i64(), Some(1));
    assert_ne!(sandbox.remote_journal(), published);
}

fn assert_redacted_mismatch(a: &Machine, expected: &str, secret: &str) {
    let json = mismatch(a.run(["sync", "--json", "--expect-remote", expected]));
    let human = a.run(["sync", "--expect-remote", expected]);
    assert_eq!(human.returncode(), 1, "{}", human.stderr);
    for said in [json, human.stderr] {
        assert!(!said.contains(secret), "leaked {secret:?} in {said}");
    }
}

#[test]
fn remote_expectation_mismatch_redacts_credentials_from_stderr() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex").synced();

    for (expected, secret) in [
        (
            "https://user:supersecret@example.com/org/repo.git",
            "supersecret",
        ),
        ("https://token-only@example.com/org/repo.git", "token-only"),
        ("ssh://git:topsecret@example.com/org/repo.git", "topsecret"),
        (
            "https://example.com/org/repo.git?access_token=querysecret",
            "querysecret",
        ),
    ] {
        assert_redacted_mismatch(&a, expected, secret);
    }

    let remote = "https://user:actualsecret@example.com/org/repo.git";
    let same_host = remote_mismatch(&a, remote, remote);
    assert!(!same_host.contains("actualsecret"), "{same_host}");

    let query_both = remote_mismatch(
        &a,
        "https://example.com/org/repo.git?access_token=actualquery",
        "https://example.com/org/repo.git?access_token=expectedquery",
    );
    for secret in ["actualquery", "expectedquery"] {
        assert!(
            !query_both.contains(secret),
            "leaked {secret:?} in {query_both}"
        );
    }
    assert!(query_both.contains("(credentials omitted)"), "{query_both}");
}

#[test]
fn remote_expectation_refuses_lossy_question_mark_for_non_utf8_path() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");

    let raw_remote = OsStr::from_bytes(b"/nonexistent/repo-\xff.git");
    let refused = remote_mismatch(&a, raw_remote, "/nonexistent/repo-?.git");
    assert!(
        refused.contains(r"\\udcff"),
        "expected reversible byte escape in {refused}"
    );
}

#[test]
fn removing_an_expected_remote_is_an_expectation_mismatch() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let remote = a.bead(["snapshot"]).unwrap()["remote"]
        .as_str()
        .unwrap()
        .to_owned();
    git(["remote", "remove", "origin"], Some(a.checkout()));

    mismatch(a.run(["sync", "--json", "--expect-remote", &remote]));
    for (expected, secret) in [
        (
            "https://user:removedsecret@example.com/org/repo.git",
            "removedsecret",
        ),
        (
            "https://example.com/org/repo.git?access_token=removedquery",
            "removedquery",
        ),
    ] {
        assert_redacted_mismatch(&a, expected, secret);
    }

    let unguarded = a.run(["sync", "--json"]);
    assert_eq!(code(&unguarded), "NO_REMOTE", "{}", unguarded.stderr);
}

#[test]
fn non_utf8_remote_reported_by_info_and_snapshot_cannot_match_a_question_mark_path() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let snapshot = offline_snapshot(&a, OsStr::from_bytes(b"/nonexistent/repo-\xff.git"));
    let remote_id = snapshot["remote_id"].as_str().unwrap();
    assert!(remote_id.starts_with("sha256:"), "{remote_id:?}");
    let shown = snapshot["remote"].as_str().unwrap();
    assert!(shown.starts_with("unknown (non-utf8: "), "{shown:?}");
    assert_ne!(shown, "/nonexistent/repo-?.git");

    remote_mismatch(&a, "/nonexistent/repo-?.git", shown);
    mismatch(a.run(["sync", "--json", "--expect-remote", shown]));
    remote_mismatch(
        &a,
        OsStr::from_bytes(b"/nonexistent/repo-\xfe.git"),
        remote_id,
    );

    let guarded_unchanged = a.run(["sync", "--json", "--expect-remote", remote_id]);
    assert_eq!(
        code(&guarded_unchanged),
        "REMOTE_UNREACHABLE",
        "matching non-UTF-8 remote_id should pass the guard: {}",
        guarded_unchanged.stderr
    );
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 filenames")]
fn guarded_sync_succeeds_through_non_utf8_remote_id() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let bare = sandbox.bare(OsStr::from_bytes(b"remote-\xff.git"));
    let snapshot = offline_snapshot(&a, bare);
    let remote_id = snapshot["remote_id"].as_str().unwrap();
    let synced = a.bead(["sync", "--expect-remote", remote_id]).unwrap();
    assert_eq!(synced["pushed"].as_i64(), Some(1));
}

#[test]
fn malformed_credential_bearing_remote_expectations_never_leak_secrets() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");
    let cases = [
        (
            " https://user:leadingsecret@example.com/org/repo.git",
            "leadingsecret",
        ),
        (
            "https:/demo:missingslash@example.invalid/project.git",
            "missingslash",
        ),
        (
            "bad https://user:prefixedsecret@example.com/org/repo.git",
            "prefixedsecret",
        ),
        (
            "a::b::c://user:triplesecret@example.com/org/repo.git",
            "triplesecret",
        ),
        ("user:baresecret@example.com/org/repo.git", "baresecret"),
        (
            "example.com/org/repo.git?access_token=barequery",
            "barequery",
        ),
    ];

    for (expected, secret) in cases {
        assert_redacted_mismatch(&a, expected, secret);
    }

    git(["remote", "remove", "origin"], Some(a.checkout()));
    for (expected, secret) in cases {
        assert_redacted_mismatch(&a, expected, secret);
    }
}

#[test]
fn malformed_actual_remote_is_not_echoed_on_mismatch() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex");

    for (actual, secret) in [
        (
            " https://user:actualleading@example.com/org/repo.git",
            "actualleading",
        ),
        (
            "https:/demo:actualmissing@example.com/org/repo.git",
            "actualmissing",
        ),
    ] {
        let refused = mismatch(
            a.cmd(["sync", "--json", "--expect-remote", "/other.git"])
                .env("BEAD_REMOTE", actual)
                .run(),
        );
        assert!(!refused.contains(secret), "leaked {secret:?} in {refused}");
    }
}
