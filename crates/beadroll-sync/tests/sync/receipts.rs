//! An accepted receipt carries commitment across invocations, even when the confirming command
//! failed before it could retire its pending twin.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::{Format, Int, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_store::{Endpoint, glob_ending, pending_files};
use beadroll_sync::{Mode, NetworkMode, coordinated, synchronise, unpublished_count};
use beadroll_test_support::{Machine, json, skipped_as_root};

use crate::support::{Gate, actor, alongside, claim_command, sandbox, text, workspace};

#[test]
fn a_confirmed_attempts_receipt_recovers_commitment_without_another_transaction() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let error = claim_command(&ws, &actor, &key).expect_err("stopped after confirmation");
    assert_eq!(error.code(), Code::Io);
    assert_eq!(ws.settings.failpoints.hits("ownership.after-confirm"), 1);
    assert!(ws.committed(), "the error does not undo confirmation");
    assert!(
        !ws.wrote(),
        "confirmation failed before publication bookkeeping"
    );
    assert_eq!(pending_files(&ws).len(), 1);
    assert_eq!(glob_ending(&ws.dir.join("pending"), ".command").len(), 1);
    let accepted = a.show(&key)["claim"].clone();
    assert_eq!(accepted["agent"], actor.value["agent"]);
    assert_eq!(accepted["thread"], actor.value["thread"]);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert!(
        !retry.committed(),
        "a new invocation has no recorded effect yet"
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("recognised retry"),
        Mode::Online
    );
    assert!(
        retry.committed(),
        "the accepted receipt belongs to this request"
    );
    assert!(!retry.wrote());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(pending_files(&retry).is_empty());
    assert!(glob_ending(&retry.dir.join("pending"), ".command").is_empty());
    assert_eq!(a.show(&key)["claim"], accepted);
}

/// A recognised retry succeeds and must retire any newer unaccepted settled receipts of the same
/// actor rather than leaking them in `pending/`.
#[test]
fn a_recognised_retry_retires_newer_unaccepted_receipts() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    let error = claim_command(&ws, &actor, &key).expect_err("stopped after confirmation");
    assert_eq!(error.code(), Code::Io);
    // Sync removes the confirmed pending .json while keeping its accepted .command receipt.
    synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("sync confirms");
    assert!(pending_files(&ws).is_empty());
    let receipts = glob_ending(&ws.dir.join("pending"), ".command");
    assert_eq!(receipts.len(), 1);
    let accepted_receipt = std::fs::read(&receipts[0]).expect("accepted receipt bytes");

    // Place a lexically newer settled unaccepted receipt for the same actor (as left by a later
    // fenced attempt that never landed).
    let newer = ws
        .dir
        .join("pending")
        .join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, &accepted_receipt).expect("write newer unaccepted receipt");
    assert_eq!(glob_ending(&ws.dir.join("pending"), ".command").len(), 2);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("recognised retry"),
        Mode::Online
    );
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(
        glob_ending(&retry.dir.join("pending"), ".command").is_empty(),
        "both the recognised receipt and the newer unaccepted receipt must be retired"
    );
}

/// A coordinated command that emits sequential journal events without an ownership attempt leaves
/// those events local and must mark the workspace unpublished.
#[test]
fn a_coordinated_sequential_only_write_marks_the_workspace_unpublished() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let ws = workspace(&a, sandbox.origin(), &[]);
    let actor = actor(&a);
    let mode = coordinated(
        &ws,
        &actor,
        NetworkMode::Online,
        None,
        "seq-only",
        |tx, mode| -> Result<Mode, beadroll_sync::Error> {
            let uid = tx.state()?.resolve(&key).expect("issue").uid().to_string();
            let mut data = Object::new();
            data.insert("text".into(), Value::from("local note"));
            tx.emit(OpName::Comment, Some(&uid), data, None)?;
            Ok(mode)
        },
    )
    .expect("sequential-only coordinated write");
    assert_eq!(mode, Mode::Online);
    assert!(
        ws.wrote(),
        "sequential events appended without publication must mark the workspace unpublished"
    );
}

/// Restores a directory's permissions on drop so temporary test cleanup always succeeds.
struct RestoreMode(PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

/// When an accepted receipt matches this retry but retiring a newer unaccepted receipt fails,
/// commitment is still recorded immediately on the workspace and the matching receipt stays on
/// disk so a subsequent retry still recognises it without entering the builder.
#[test]
fn a_recognised_retry_records_commitment_even_when_retiring_newer_receipts_fails() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    assert_eq!(
        claim_command(&ws, &actor, &key)
            .expect_err("stopped after confirmation")
            .code(),
        Code::Io
    );
    synchronise(&ws, &Endpoint::at(sandbox.origin())).expect("sync confirms");
    let pending = ws.dir.join("pending");
    let receipts = glob_ending(&pending, ".command");
    assert_eq!(receipts.len(), 1);
    let accepted = receipts[0].clone();
    let accepted_bytes = std::fs::read(&accepted).expect("accepted receipt bytes");
    let newer = pending.join("ffffffff-ffff-7fff-8fff-ffffffffffff.command");
    std::fs::write(&newer, &accepted_bytes).expect("write newer unaccepted receipt");

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let blocked = {
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _restore = RestoreMode(pending.clone(), 0o700);
        claim_command(&retry, &actor, &key).expect_err("unlinking newer receipt fails with IO")
    };
    assert_eq!(blocked.code(), Code::Io);
    assert!(
        retry.committed(),
        "recognition must record commitment before fallible receipt cleanup"
    );
    assert!(
        accepted.exists(),
        "matching accepted receipt must survive failed cleanup"
    );
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );

    let recovered = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&recovered, &actor, &key).expect("subsequent retry succeeds"),
        Mode::Online
    );
    assert!(recovered.committed());
    assert_eq!(
        recovered
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
}

/// Writes a lexically older settled unaccepted receipt for `actor` in `ws`'s `pending/`.
fn write_older_receipt(ws: &beadroll_store::Workspace, actor: &beadroll_store::Actor) -> PathBuf {
    let pending = ws.dir.join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let older = pending.join("00000000-0000-7000-8000-000000000001.command");
    let sig = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "older"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    std::fs::write(&older, sig.as_bytes()).unwrap();
    older
}

/// When an ownership-only lost acknowledgement is recovered by the next round's merge on a fresh
/// workspace (with no prior sequential append), commitment and merged remote counts are recorded
/// before retiring older deferred receipts; if that retirement fails, the attempt's own receipt
/// stays on disk for retry.
#[test]
fn a_recovered_lost_acknowledgement_records_commitment_before_receipt_cleanup_fails() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).expect("an issue")["id"]);
    b.bead(["sync"]);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-commit");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("push.reply=fail-reply;backoff={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");
    let claims = ws.events_dir.join(a.id()).join("claims");
    let older = write_older_receipt(&ws, &actor);
    assert!(!ws.committed(), "fresh workspace starts uncommitted");

    let (result, met) = alongside(
        || claim_command(&ws, &actor, &key),
        |done| {
            // Confirm round 1's ownership-only attempt is still unconfirmed locally, then replace
            // the older receipt with a directory so retiring it fails portably (even as root)
            // during Recovery::check.
            gate.meet(done, || {
                assert!(
                    glob_ending(&claims, ".json").is_empty(),
                    "uncertain ownership-only push must not have confirmed locally yet"
                );
                std::fs::remove_file(&older).unwrap();
                std::fs::create_dir(&older).unwrap();
            })
        },
    );
    assert!(met.is_some(), "backoff gate reached");
    let error = result.expect_err("failing to retire older receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        ws.committed(),
        "lost-acknowledgement recovery must record commitment before receipt cleanup"
    );
    assert!(!ws.wrote());
    assert_eq!(
        unpublished_count(&ws).expect("unpublished after lost-ack recovery cleanup failure"),
        Some(Int::from(0)),
        "merged remote counts must be saved before older receipt cleanup fails"
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "bead info must see zero unpublished events once lost-ack recovery saved counts"
    );
    std::fs::remove_dir(&older).unwrap();
    // Our own accepted receipt survived the cleanup failure so a retry still recognises it.
    assert_eq!(glob_ending(&pending, ".command").len(), 1);
    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("retry recognises accepted receipt"),
        Mode::Online
    );
    assert!(retry.committed());
    assert!(!retry.wrote());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert!(b.show(&key).get("claim").is_some());
}

/// After an accepted claim is confirmed in `claims/`, its pending `.json` twin is removed before
/// older deferred receipts are retired, while its `.command` receipt stays until retirement
/// succeeds: if retiring an older receipt fails with `IO`, `bead show` and `bead info` must not
/// report the confirmed claim as pending, and a retry must still recognise the accepted receipt.
#[test]
fn a_confirmed_claim_drops_its_pending_twin_before_retiring_older_receipts() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "confirmed-stale-retire");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("publish.before={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");
    let older = write_older_receipt(&ws, &actor);

    let (result, met) = alongside(
        || claim_command(&ws, &actor, &key),
        |done| {
            // Make retiring the older receipt fail portably (even as root) after `settle` already
            // scheduled it for post-success retirement.
            gate.meet(done, || {
                std::fs::remove_file(&older).unwrap();
                std::fs::create_dir(&older).unwrap();
            })
        },
    );
    assert!(met.is_some(), "publish.before gate reached");
    let error = result.expect_err("failing to retire older receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(ws.committed());
    assert!(!ws.wrote());

    std::fs::remove_dir(&older).unwrap();
    assert!(
        pending_files(&ws).is_empty(),
        "confirmed pending .json twin must already be gone before older receipts retire"
    );
    let shown = a.show(&key);
    assert!(shown.get("claim").is_some(), "active claim must be shown");
    assert!(
        shown.get("unconfirmed").is_none(),
        "confirmed claim must not also be reported as unconfirmed: {shown:?}"
    );
    let info = a.bead(["info"]).expect("info");
    assert_eq!(
        info["pending_ownership"].as_array().map(<[_]>::len),
        Some(0),
        "confirmed claim must not appear in pending_ownership: {info:?}"
    );
    assert_eq!(
        glob_ending(&pending, ".command").len(),
        1,
        "this claim's .command receipt must remain on disk until retirement finishes"
    );

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&retry, &actor, &key).expect("retry recognises accepted receipt"),
        Mode::Online
    );
    assert!(retry.committed());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
}
