use beadroll_test_support::{Machine, git, parse_json};

use super::mismatch;

#[test]
fn snapshot_omits_query_credentials_and_guards_sync_with_remote_id() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a").initialized("ex").synced();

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
    let parsed = parse_json(&with_query.stdout).unwrap();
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
    let info_parsed = parse_json(&info_with_query.stdout).unwrap();
    assert_eq!(info_parsed["remote_id"], parsed["remote_id"]);

    let check = |url, expected: &str| {
        mismatch(
            a.cmd(["sync", "--json", "--expect-remote", expected])
                .env("BEAD_REMOTE", url)
                .run(),
        )
    };
    let stripped = check(query_url, "https://example.invalid/repo.git");
    assert!(!stripped.contains("SAMPLE"), "{stripped}");

    for other in [
        "https://example.invalid/repo.git",
        "https://example.invalid/repo.git?access_token=OTHER",
        &query_id,
    ] {
        check(other, &query_id);
    }
}

#[test]
fn relative_remote_id_binds_to_the_checkout_destination() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "rel");
    let make_checkout = |dir_name: &str| {
        let parent = sandbox.root().join(dir_name);
        std::fs::create_dir(&parent).unwrap();
        let upstream = parent.join("upstream.git");
        git(["init", "--bare", "-q", upstream.to_str().unwrap()], None);
        let repo = parent.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(["init", "-q"], Some(&repo));
        git(["remote", "add", "origin", "../upstream.git"], Some(&repo));
        (repo, upstream)
    };
    let (repo_a, upstream_a) = make_checkout("rel-a");
    let (repo_b, upstream_b) = make_checkout("rel-b");
    let sub_a = repo_a.join("sub");
    std::fs::create_dir(&sub_a).unwrap();

    machine
        .cmd(["init", "--prefix", "ex", "--offline"])
        .cwd(&repo_a)
        .env("BEAD_WORKSPACE", "shared-rel")
        .json();
    let snap_a = machine
        .cmd(["snapshot"])
        .cwd(&repo_a)
        .env("BEAD_WORKSPACE", "shared-rel")
        .json()
        .unwrap();
    let info_sub = machine
        .cmd(["info"])
        .cwd(&sub_a)
        .env("BEAD_WORKSPACE", "shared-rel")
        .json()
        .unwrap();
    let snap_b = machine
        .cmd(["snapshot"])
        .cwd(&repo_b)
        .env("BEAD_WORKSPACE", "shared-rel")
        .json()
        .unwrap();

    assert_eq!(snap_a["remote"], snap_b["remote"]);
    assert_eq!(snap_a["remote_id"], info_sub["remote_id"]);
    assert_ne!(snap_a["remote_id"], snap_b["remote_id"]);

    let id_a = snap_a["remote_id"].as_str().unwrap().to_owned();
    mismatch(
        machine
            .cmd(["sync", "--json", "--expect-remote", &id_a])
            .cwd(&repo_b)
            .env("BEAD_WORKSPACE", "shared-rel")
            .run(),
    );
    let refs_b = git(["for-each-ref", "refs/beads"], Some(&upstream_b));
    assert!(refs_b.trim().is_empty(), "synced to wrong repo: {refs_b}");

    let right_checkout = machine
        .cmd(["sync", "--expect-remote", &id_a])
        .cwd(&sub_a)
        .env("BEAD_WORKSPACE", "shared-rel")
        .json()
        .unwrap();
    assert_eq!(right_checkout["pushed"].as_i64(), Some(1));
    let refs_a = git(["for-each-ref", "refs/beads"], Some(&upstream_a));
    assert!(refs_a.contains("refs/beads/journal"), "{refs_a}");
}
