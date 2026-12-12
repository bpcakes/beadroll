use beadroll_core::code::Code;
use beadroll_core::json::{Int, Value};
use beadroll_store::{Endpoint, glob_ending, layout, pending_files, published_to};
use beadroll_sync::{Mode, NetworkMode, synchronise, unpublished_count};
use beadroll_test_support::{Json, Machine, Sandbox, git, parse_json, skipped_as_root};

use crate::support::{
    ConfirmedClaim, Gate, RestoreMode, actor, alongside, assert_no_transaction, claim,
    claim_command, coordinated, lost_acknowledgement, release_command, retry_without_transaction,
    sandbox, stopped_after_confirmation, text, workspace,
};

fn held_issue(sandbox: &Sandbox) -> (Machine, Machine, String) {
    let a = Machine::new(sandbox, "a");
    let b = Machine::new(sandbox, "b");
    let a = a.initialized("ex");
    let key = a.create("held");
    a.bead(["claim", &key]);
    (a, b.synced(), key)
}

#[test]
fn a_recognised_retry_preserves_intervening_offline_writes_as_unpublished() {
    let sandbox = sandbox();
    let (a, b, key) = held_issue(&sandbox);
    let actor = actor(&a);

    let failed = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    assert_eq!(
        release_command(&failed, &actor, &key)
            .expect_err("after-confirm error retains receipt")
            .code(),
        Code::Io
    );

    let offline_key = text(
        &a.bead([
            "create",
            "offline after release",
            "--offline",
            "--actor",
            "other",
        ])
        .expect("offline create")["id"],
    );

    let retry = retry_without_transaction(&sandbox, &a);
    assert_eq!(
        release_command(&retry, &actor, &key).expect("retry recognises accepted release"),
        Mode::Online
    );
    assert_no_transaction(&retry);
    assert_eq!(
        unpublished_count(&retry).expect("unpublished count after recognised retry"),
        Some(Int::from(1))
    );
    assert_eq!(
        a.bead(["info"]).expect("info")["unpublished"].as_i64(),
        Some(1)
    );

    let synced =
        synchronise(&retry, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync publishes");
    assert_eq!(synced.pushed, 1);
    assert_eq!(
        unpublished_count(&retry).expect("unpublished count after sync"),
        Some(Int::from(0))
    );
    assert!(a.bead(["info"]).expect("info").get("unpublished").is_none());
    b.bead(["sync"]);
    assert_eq!(
        text(&b.show(&offline_key)["title"]),
        "offline after release"
    );
}

#[test]
fn a_recovered_lost_acknowledgement_preserves_intervening_offline_writes_as_unpublished() {
    let sandbox = sandbox();
    let (a, b, key) = held_issue(&sandbox);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "offline-during-backoff");
    let ws = lost_acknowledgement(&sandbox, &a, &gate);

    let (result, offline_key) = alongside(
        || release_command(&ws, &actor, &key),
        |done| {
            gate.meet(done, || {
                text(
                    &a.bead([
                        "create",
                        "offline during backoff",
                        "--offline",
                        "--actor",
                        "other",
                    ])
                    .expect("offline create")["id"],
                )
            })
        },
    );
    let offline_key = offline_key.expect("backoff gate reached");
    assert_eq!(result.expect("recovered release succeeds"), Mode::Online);
    assert!(ws.committed());
    assert!(!ws.wrote());
    assert_eq!(
        unpublished_count(&ws).expect("unpublished count after recovery"),
        Some(Int::from(1))
    );
    assert_eq!(
        a.bead(["info"]).expect("info")["unpublished"].as_i64(),
        Some(1)
    );

    let synced =
        synchronise(&ws, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync publishes");
    assert_eq!(synced.pushed, 1);
    assert_eq!(
        unpublished_count(&ws).expect("unpublished count after sync"),
        Some(Int::from(0))
    );
    assert!(a.bead(["info"]).expect("info").get("unpublished").is_none());
    b.bead(["sync"]);
    assert_eq!(
        text(&b.show(&offline_key)["title"]),
        "offline during backoff"
    );
}

#[test]
fn a_recognised_retry_against_an_empty_remote_persists_empty_published_counts() {
    let sandbox = sandbox();
    let ConfirmedClaim {
        a,
        actor,
        key,
        ws: failed,
    } = stopped_after_confirmation(&sandbox);
    synchronise(&failed, &Endpoint::at(sandbox.origin()).unwrap()).expect("sync on origin");
    assert_eq!(
        unpublished_count(&failed).expect("unpublished on origin"),
        Some(Int::from(0))
    );

    let empty_remote = sandbox.root().join("empty-remote.git");
    git(
        ["init", "-q", "--bare", empty_remote.to_str().unwrap()],
        None,
    );

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[
            ("BEAD_REMOTE", empty_remote.to_str().unwrap()),
            ("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)"),
        ],
    );
    let signature =
        std::fs::read_to_string(&glob_ending(&retry.dir.join("pending"), ".command")[0])
            .expect("accepted receipt signature");
    let mode = coordinated(
        &retry,
        &actor,
        NetworkMode::Online,
        Some(empty_remote.as_os_str()),
        &signature,
        |tx, mode| claim(tx, mode, &key),
    )
    .expect("retry against empty remote recognises accepted receipt");
    assert_eq!(mode, Mode::Online);
    assert_no_transaction(&retry);

    let raw_meta = std::fs::read_to_string(retry.dir.join(layout::META)).expect("meta.json");
    let meta = parse_json(&raw_meta).expect("meta.json parses");
    assert_eq!(
        meta["published"],
        Json::Object(Default::default()),
        "empty remote retry must replace published counts with an empty object: {meta:?}"
    );
    let Value::Str(expected_to) = published_to(&retry, &Endpoint::at(&empty_remote).unwrap())
    else {
        panic!("expected string published_to");
    };
    assert_eq!(
        meta["published_to"].as_str(),
        Some(expected_to.as_str()),
        "published_to must name the empty remote: {meta:?}"
    );

    assert_eq!(
        unpublished_count(&retry).expect("unpublished on empty remote"),
        Some(Int::from(3))
    );
    let info_run = a
        .cmd(["info", "--json"])
        .env("BEAD_REMOTE", &empty_remote)
        .run();
    assert_eq!(info_run.returncode(), 0, "{}", info_run.stderr);
    let info = parse_json(&info_run.stdout).expect("info json");
    assert_eq!(
        info["unpublished"].as_i64(),
        Some(3),
        "empty remote must report all local events as unpublished: {info:?}"
    );
}

#[test]
fn a_recognised_retry_saves_merged_counts_even_when_retiring_newer_receipts_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let ConfirmedClaim {
        a,
        actor,
        key,
        ws: failed,
    } = stopped_after_confirmation(&sandbox);
    for pending_json in pending_files(&failed).unwrap() {
        std::fs::remove_file(pending_json).unwrap();
    }
    assert_eq!(
        a.bead(["info"]).expect("info before retry")["unpublished"].as_i64(),
        Some(1)
    );
    let pending = failed.dir.join("pending");
    let accepted = glob_ending(&pending, ".command")[0].clone();
    let accepted_bytes = std::fs::read(&accepted).expect("accepted receipt bytes");
    let newer = pending.join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, &accepted_bytes).expect("write newer unaccepted receipt");

    let retry = retry_without_transaction(&sandbox, &a);
    let error = {
        let _restore = RestoreMode::set(&pending, 0o500);
        claim_command(&retry, &actor, &key).expect_err("retiring newer receipt fails with IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert!(retry.committed());
    assert!(accepted.exists(), "accepted receipt stays on disk");
    assert_eq!(
        unpublished_count(&retry).expect("unpublished after failed cleanup"),
        Some(Int::from(0)),
        "merged remote counts must be saved before receipt cleanup fails"
    );
    assert!(
        a.bead(["info"])
            .expect("info after retry")
            .get("unpublished")
            .is_none(),
        "bead info must no longer report the already-published claim as unpublished"
    );
}
