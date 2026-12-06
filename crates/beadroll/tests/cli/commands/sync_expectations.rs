use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_test_support::{Machine, code, git, git_command};

#[test]
fn sync_exchanges_only_through_the_remote_and_ref_it_expects() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let info = a.bead(["info"]).unwrap();
    let remote = info["remote"].as_str().unwrap().to_owned();
    let ref_name = info["ref"].as_str().unwrap().to_owned();
    a.bead(["create", "made offline", "--offline"]);
    let published = sandbox.remote_journal();
    assert!(published.is_some());

    let elsewhere = a.run(["sync", "--json", "--expect-remote", "/elsewhere.git"]);
    assert_eq!(
        code(&elsewhere),
        "EXPECTATION_MISMATCH",
        "{}",
        elsewhere.stderr
    );
    let other_ref = a.run(["sync", "--json", "--expect-ref", "refs/beads/other"]);
    assert_eq!(
        code(&other_ref),
        "EXPECTATION_MISMATCH",
        "{}",
        other_ref.stderr
    );
    assert_eq!(sandbox.remote_journal(), published);

    let config = a.checkout().join(".beadroll.json");
    std::fs::write(&config, "{\n \"ref\": \"refs/beads/other\"\n}\n").unwrap();
    let moved = a.run([
        "sync",
        "--json",
        "--expect-remote",
        &remote,
        "--expect-ref",
        &ref_name,
    ]);
    assert_eq!(code(&moved), "EXPECTATION_MISMATCH", "{}", moved.stderr);
    assert!(
        moved.stderr.contains("refs/beads/other"),
        "{}",
        moved.stderr
    );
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

#[test]
fn remote_expectation_mismatch_redacts_credentials_from_stderr() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);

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
        for args in [
            &["sync", "--json", "--expect-remote", expected][..],
            &["sync", "--expect-remote", expected][..],
        ] {
            let refused = a.run(args);
            assert_eq!(refused.returncode(), 1, "{}", refused.stderr);
            if args.contains(&"--json") {
                assert_eq!(code(&refused), "EXPECTATION_MISMATCH", "{}", refused.stderr);
            }
            assert!(
                !refused.stderr.contains(secret),
                "leaked {secret:?} in {}",
                refused.stderr
            );
        }
    }

    let same_host = a.run([
        "sync",
        "--json",
        "--remote",
        "https://user:actualsecret@example.com/org/repo.git",
        "--expect-remote",
        "https://user:actualsecret@example.com/org/repo.git",
    ]);
    assert_eq!(
        code(&same_host),
        "EXPECTATION_MISMATCH",
        "{}",
        same_host.stderr
    );
    assert!(
        !same_host.stderr.contains("actualsecret"),
        "leaked password in {}",
        same_host.stderr
    );

    let query_both = a.run([
        "sync",
        "--json",
        "--remote",
        "https://example.com/org/repo.git?access_token=actualquery",
        "--expect-remote",
        "https://example.com/org/repo.git?access_token=expectedquery",
    ]);
    assert_eq!(
        code(&query_both),
        "EXPECTATION_MISMATCH",
        "{}",
        query_both.stderr
    );
    for secret in ["actualquery", "expectedquery"] {
        assert!(
            !query_both.stderr.contains(secret),
            "leaked {secret:?} in {}",
            query_both.stderr
        );
    }
    assert!(
        query_both.stderr.contains("(credentials omitted)"),
        "{}",
        query_both.stderr
    );
}

#[test]
fn remote_expectation_refuses_lossy_question_mark_for_non_utf8_path() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);

    let raw_remote = OsStr::from_bytes(b"/nonexistent/repo-\xff.git");
    let refused = a
        .cmd([
            OsStr::new("sync"),
            OsStr::new("--json"),
            OsStr::new("--remote"),
            raw_remote,
            OsStr::new("--expect-remote"),
            OsStr::new("/nonexistent/repo-?.git"),
        ])
        .run();
    assert_eq!(code(&refused), "EXPECTATION_MISMATCH", "{}", refused.stderr);
    assert!(
        refused.stderr.contains(r"\\udcff"),
        "expected reversible byte escape in {}",
        refused.stderr
    );
}

#[test]
fn removing_an_expected_remote_is_an_expectation_mismatch() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let remote = a.bead(["snapshot"]).unwrap()["remote"]
        .as_str()
        .unwrap()
        .to_owned();
    git(["remote", "remove", "origin"], Some(a.checkout()));

    let guarded = a.run(["sync", "--json", "--expect-remote", &remote]);
    assert_eq!(code(&guarded), "EXPECTATION_MISMATCH", "{}", guarded.stderr);

    let secret_guarded = a.run([
        "sync",
        "--json",
        "--expect-remote",
        "https://user:removedsecret@example.com/org/repo.git",
    ]);
    assert_eq!(
        code(&secret_guarded),
        "EXPECTATION_MISMATCH",
        "{}",
        secret_guarded.stderr
    );
    assert!(
        !secret_guarded.stderr.contains("removedsecret"),
        "leaked password in {}",
        secret_guarded.stderr
    );

    let query_removed = a.run([
        "sync",
        "--json",
        "--expect-remote",
        "https://example.com/org/repo.git?access_token=removedquery",
    ]);
    assert_eq!(
        code(&query_removed),
        "EXPECTATION_MISMATCH",
        "{}",
        query_removed.stderr
    );
    assert!(
        !query_removed.stderr.contains("removedquery"),
        "leaked query token in {}",
        query_removed.stderr
    );

    let unguarded = a.run(["sync", "--json"]);
    assert_eq!(code(&unguarded), "NO_REMOTE", "{}", unguarded.stderr);
}

#[test]
fn non_utf8_remote_reported_by_info_and_snapshot_cannot_match_a_question_mark_path() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let status = git_command()
        .args([
            OsStr::new("config"),
            OsStr::new("remote.origin.url"),
            OsStr::from_bytes(b"/nonexistent/repo-\xff.git"),
        ])
        .current_dir(a.checkout())
        .status()
        .unwrap();
    assert!(status.success());
    a.bead(["init", "--prefix", "ex", "--offline"]);

    let info = a.bead(["info"]).unwrap();
    let snapshot = a.bead(["snapshot"]).unwrap();
    assert_eq!(info["remote"], snapshot["remote"]);
    let shown = snapshot["remote"].as_str().unwrap();
    assert!(shown.starts_with("unknown (non-utf8: "), "{shown:?}");
    assert_ne!(shown, "/nonexistent/repo-?.git");

    let switched = a.run([
        "sync",
        "--json",
        "--remote",
        "/nonexistent/repo-?.git",
        "--expect-remote",
        shown,
    ]);
    assert_eq!(
        code(&switched),
        "EXPECTATION_MISMATCH",
        "{}",
        switched.stderr
    );

    let unchanged = a.run(["sync", "--json", "--expect-remote", shown]);
    assert_eq!(
        code(&unchanged),
        "EXPECTATION_MISMATCH",
        "{}",
        unchanged.stderr
    );
}

#[test]
fn malformed_credential_bearing_remote_expectations_never_leak_secrets() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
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
        for args in [
            &["sync", "--json", "--expect-remote", expected][..],
            &["sync", "--expect-remote", expected][..],
        ] {
            let refused = a.run(args);
            assert_eq!(refused.returncode(), 1, "{}", refused.stderr);
            if args.contains(&"--json") {
                assert_eq!(code(&refused), "EXPECTATION_MISMATCH", "{}", refused.stderr);
            }
            assert!(
                !refused.stderr.contains(secret),
                "leaked {secret:?} in {}",
                refused.stderr
            );
        }
    }

    git(["remote", "remove", "origin"], Some(a.checkout()));
    for (expected, secret) in cases {
        let refused = a.run(["sync", "--json", "--expect-remote", expected]);
        assert_eq!(code(&refused), "EXPECTATION_MISMATCH", "{}", refused.stderr);
        assert!(
            !refused.stderr.contains(secret),
            "leaked {secret:?} with no remote in {}",
            refused.stderr
        );
    }
}

#[test]
fn snapshot_omits_query_credentials_and_guards_sync_with_remote_id() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);

    let snapshot = a.bead(["snapshot"]).unwrap();
    let remote_id = snapshot["remote_id"].as_str().unwrap().to_owned();
    let ref_name = snapshot["ref"].as_str().unwrap().to_owned();
    assert!(remote_id.starts_with("sha256:"), "{remote_id}");
    a.bead(["create", "guarded by digest", "--offline"]);
    let synced = a
        .bead([
            "sync",
            "--expect-remote",
            &remote_id,
            "--expect-ref",
            &ref_name,
        ])
        .unwrap();
    assert_eq!(synced["pushed"].as_i64(), Some(1));

    let query_url = "https://example.invalid/repo.git?access_token=SAMPLE";
    let with_query = a
        .cmd(["snapshot", "--json"])
        .env("BEAD_REMOTE", query_url)
        .run();
    assert_eq!(with_query.returncode(), 0, "{}", with_query.stderr);
    assert!(
        !with_query.stdout.contains("SAMPLE"),
        "snapshot leaked query token: {}",
        with_query.stdout
    );
    let parsed = beadroll_test_support::parse_json(&with_query.stdout).unwrap();
    assert_eq!(
        parsed["remote"].as_str(),
        Some("https://example.invalid/repo.git")
    );
    let query_id = parsed["remote_id"].as_str().unwrap().to_owned();
    assert!(query_id.starts_with("sha256:"), "{query_id}");
    assert_ne!(query_id, remote_id);
    let info_with_query = a
        .cmd(["info", "--json"])
        .env("BEAD_REMOTE", query_url)
        .run();
    assert_eq!(
        info_with_query.returncode(),
        0,
        "{}",
        info_with_query.stderr
    );
    let info_parsed = beadroll_test_support::parse_json(&info_with_query.stdout).unwrap();
    assert_eq!(info_parsed["remote_id"], parsed["remote_id"]);

    let stripped_does_not_match = a
        .cmd([
            "sync",
            "--json",
            "--expect-remote",
            "https://example.invalid/repo.git",
        ])
        .env("BEAD_REMOTE", query_url)
        .run();
    assert_eq!(
        code(&stripped_does_not_match),
        "EXPECTATION_MISMATCH",
        "{}",
        stripped_does_not_match.stderr
    );
    assert!(
        !stripped_does_not_match.stderr.contains("SAMPLE"),
        "{}",
        stripped_does_not_match.stderr
    );

    for other in [
        "https://example.invalid/repo.git",
        "https://example.invalid/repo.git?access_token=OTHER",
    ] {
        let changed = a
            .cmd(["sync", "--json", "--expect-remote", &query_id])
            .env("BEAD_REMOTE", other)
            .run();
        assert_eq!(code(&changed), "EXPECTATION_MISMATCH", "{}", changed.stderr);
    }

    let literal_id_as_url = a
        .cmd(["sync", "--json", "--expect-remote", &query_id])
        .env("BEAD_REMOTE", &query_id)
        .run();
    assert_eq!(
        code(&literal_id_as_url),
        "EXPECTATION_MISMATCH",
        "{}",
        literal_id_as_url.stderr
    );
}

#[test]
fn malformed_actual_remote_is_not_echoed_on_mismatch() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);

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
        let refused = a
            .cmd(["sync", "--json", "--expect-remote", "/other.git"])
            .env("BEAD_REMOTE", actual)
            .run();
        assert_eq!(code(&refused), "EXPECTATION_MISMATCH", "{}", refused.stderr);
        assert!(
            !refused.stderr.contains(secret),
            "leaked {secret:?} in {}",
            refused.stderr
        );
    }
}
