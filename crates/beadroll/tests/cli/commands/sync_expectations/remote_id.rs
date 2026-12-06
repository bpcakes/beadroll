use std::os::unix::fs::symlink;

use beadroll_test_support::{Gate, Machine, beside, code, git, parse_json};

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
    let wrong_checkout = machine
        .cmd(["sync", "--json", "--expect-remote", &id_a])
        .cwd(&repo_b)
        .env("BEAD_WORKSPACE", "shared-rel")
        .run();
    assert_eq!(
        code(&wrong_checkout),
        "EXPECTATION_MISMATCH",
        "{}",
        wrong_checkout.stderr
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

#[test]
fn guarded_sync_uses_checked_destination_when_symlink_retargets_before_fetch() {
    let sandbox = crate::sandbox();
    let machine = crate::rust_only(&sandbox, "sym");
    let parent = sandbox.root().join("sym-parent");
    std::fs::create_dir(&parent).unwrap();
    let target_a = parent.join("target-a.git");
    let target_b = parent.join("target-b.git");
    for target in [&target_a, &target_b] {
        git(["init", "--bare", "-q", target.to_str().unwrap()], None);
    }
    let link = parent.join("current.git");
    symlink(&target_a, &link).unwrap();
    let repo = parent.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(["init", "-q"], Some(&repo));
    git(["remote", "add", "origin", "../current.git"], Some(&repo));

    machine
        .cmd(["init", "--prefix", "ex", "--offline"])
        .cwd(&repo)
        .json();
    machine
        .cmd(["create", "Guarded", "--offline"])
        .cwd(&repo)
        .json();
    let snap = machine.cmd(["snapshot"]).cwd(&repo).json().unwrap();
    let id_a = snap["remote_id"].as_str().unwrap().to_owned();

    let gate = Gate::new(&sandbox, "retarget-symlink");
    let failpoints = gate.at("fetch.result");
    let (run, met) = beside(
        || {
            machine
                .cmd(["sync", "--json", "--expect-remote", &id_a])
                .cwd(&repo)
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                let replacement = parent.join("current.git.new");
                symlink(&target_b, &replacement).unwrap();
                std::fs::rename(&replacement, &link).unwrap();
            })
        },
    );
    assert!(met.is_some(), "sync never reached fetch.result");
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let synced = parse_json(&run.stdout).unwrap();
    assert_eq!(synced["remote"].as_str(), Some("../current.git"));
    assert_eq!(synced["pushed"].as_i64(), Some(2));

    let refs_a = git(["for-each-ref", "refs/beads"], Some(&target_a));
    assert!(refs_a.contains("refs/beads/journal"), "{refs_a}");
    let refs_b = git(["for-each-ref", "refs/beads"], Some(&target_b));
    assert!(
        refs_b.trim().is_empty(),
        "retargeted symlink received journal: {refs_b}"
    );

    let after = machine
        .cmd(["sync", "--json", "--expect-remote", &id_a])
        .cwd(&repo)
        .run();
    assert_eq!(code(&after), "EXPECTATION_MISMATCH", "{}", after.stderr);
    let refs_b_after = git(["for-each-ref", "refs/beads"], Some(&target_b));
    assert!(refs_b_after.trim().is_empty(), "{refs_b_after}");
}

#[test]
fn guarded_sync_refuses_to_activate_a_rewrite_matching_the_resolved_path() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "rewrite-guard");
    let parent = sandbox.root().join("rw-parent");
    std::fs::create_dir(&parent).unwrap();
    let upstream = parent.join("upstream.git");
    let redirected = parent.join("redirected.git");
    for bare in [&upstream, &redirected] {
        git(["init", "--bare", "-q", bare.to_str().unwrap()], None);
    }
    let repo = parent.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(["init", "-q"], Some(&repo));
    git(["remote", "add", "origin", "../upstream.git"], Some(&repo));
    let resolved_upstream = upstream.canonicalize().unwrap();
    let rule = format!("url.{}.insteadOf", redirected.to_str().unwrap());
    git(
        ["config", &rule, resolved_upstream.to_str().unwrap()],
        Some(&repo),
    );

    machine
        .cmd(["init", "--prefix", "ex", "--offline"])
        .cwd(&repo)
        .json();
    let snap = machine.cmd(["snapshot"]).cwd(&repo).json().unwrap();
    let id = snap["remote_id"].as_str().unwrap().to_owned();

    let refused = machine
        .cmd(["sync", "--json", "--expect-remote", &id])
        .cwd(&repo)
        .run();
    assert_eq!(code(&refused), "CONFIG", "{}", refused.stderr);
    for bare in [&upstream, &redirected] {
        let refs = git(["for-each-ref", "refs/beads"], Some(bare));
        assert!(
            refs.trim().is_empty(),
            "exchanged with {}: {refs}",
            bare.display()
        );
    }
}

#[test]
fn file_url_remote_id_tracks_symlink_target_and_pins_guarded_exchange() {
    let sandbox = crate::sandbox();
    let machine = crate::rust_only(&sandbox, "file-sym");
    let parent = sandbox.root().join("file-sym-parent");
    std::fs::create_dir(&parent).unwrap();
    let target_a = parent.join("target-a.git");
    let target_b = parent.join("target-b.git");
    for target in [&target_a, &target_b] {
        git(["init", "--bare", "-q", target.to_str().unwrap()], None);
    }
    let link = parent.join("current.git");
    symlink(&target_a, &link).unwrap();
    let file_url = format!("file://{}", link.to_str().unwrap());
    let repo = parent.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(["init", "-q"], Some(&repo));
    git(["remote", "add", "origin", &file_url], Some(&repo));

    let ws = "file-sym-ws";
    machine
        .cmd(["init", "--prefix", "ex", "--offline"])
        .cwd(&repo)
        .env("BEAD_WORKSPACE", ws)
        .json();
    machine
        .cmd(["create", "Guarded file URL", "--offline"])
        .cwd(&repo)
        .env("BEAD_WORKSPACE", ws)
        .json();
    let snap_a = machine
        .cmd(["snapshot"])
        .cwd(&repo)
        .env("BEAD_WORKSPACE", ws)
        .json()
        .unwrap();
    let id_a = snap_a["remote_id"].as_str().unwrap().to_owned();

    let retarget = |dest: &std::path::Path| {
        let replacement = parent.join("current.git.new");
        symlink(dest, &replacement).unwrap();
        std::fs::rename(&replacement, &link).unwrap();
    };
    retarget(&target_b);
    let snap_b = machine
        .cmd(["snapshot"])
        .cwd(&repo)
        .env("BEAD_WORKSPACE", ws)
        .json()
        .unwrap();
    assert_ne!(snap_a["remote_id"], snap_b["remote_id"]);
    let mismatched = machine
        .cmd(["sync", "--json", "--expect-remote", &id_a])
        .cwd(&repo)
        .env("BEAD_WORKSPACE", ws)
        .run();
    assert_eq!(
        code(&mismatched),
        "EXPECTATION_MISMATCH",
        "{}",
        mismatched.stderr
    );
    assert!(
        git(["for-each-ref", "refs/beads"], Some(&target_b))
            .trim()
            .is_empty()
    );

    retarget(&target_a);
    let gate = Gate::new(&sandbox, "retarget-file-url");
    let failpoints = gate.at("fetch.result");
    let (run, met) = beside(
        || {
            machine
                .cmd(["sync", "--json", "--expect-remote", &id_a])
                .cwd(&repo)
                .env("BEAD_WORKSPACE", ws)
                .env("BEAD_FAILPOINTS", &failpoints)
                .run()
        },
        |finished| gate.meet(finished, || retarget(&target_b)),
    );
    assert!(met.is_some(), "sync never reached fetch.result");
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let synced = parse_json(&run.stdout).unwrap();
    assert_eq!(synced["remote"].as_str(), Some(file_url.as_str()));
    assert_eq!(synced["pushed"].as_i64(), Some(2));

    let refs_a = git(["for-each-ref", "refs/beads"], Some(&target_a));
    assert!(refs_a.contains("refs/beads/journal"), "{refs_a}");
    let refs_b = git(["for-each-ref", "refs/beads"], Some(&target_b));
    assert!(
        refs_b.trim().is_empty(),
        "retargeted file URL wrote: {refs_b}"
    );
}
