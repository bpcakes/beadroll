//! Lost-acknowledgement and accepted-receipt recovery record commitment, clear the unpublished
//! flag and persist the completed merge's remote counts before unlinking confirmed pending twins
//! or retiring receipts.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::{Format, Int, Object, Value, write};
use beadroll_core::op::OpName;
use beadroll_store::{Actor, Workspace, glob_ending, pending_files};
use beadroll_sync::{Error, Mode, NetworkMode, coordinated, unpublished_count};
use beadroll_test_support::{Machine, json, skipped_as_root};

use crate::support::{Gate, actor, alongside, claim_command, sandbox, text, workspace};

/// Restores a directory's permissions on drop so temporary test cleanup always succeeds.
struct RestoreMode(PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

/// Writes a lexically older settled unaccepted receipt for `actor` in `ws`'s `pending/`.
fn write_older_receipt(ws: &Workspace, actor: &Actor) -> PathBuf {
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

/// Runs a coordinated mixed transaction (`Set` title to `"after"` + `Claim`) on `key`.
fn mixed_set_and_claim(
    ws: &Workspace,
    actor: &Actor,
    signature: &str,
    key: &str,
) -> Result<Mode, Error> {
    coordinated(
        ws,
        actor,
        NetworkMode::Online,
        None,
        signature,
        |tx, mode| -> Result<Mode, Error> {
            let (st, mut emitter) = tx.lend()?;
            let uid = st.resolve(key).expect("issue").uid().to_string();
            let mut fields = Object::new();
            fields.insert("title".into(), Value::from("after"));
            let mut set_data = Object::new();
            set_data.insert("fields".into(), Value::from(fields));
            emitter.emit(OpName::Set, Some(&uid), set_data, None)?;
            let mut claim_data = Object::new();
            claim_data.insert("mode".into(), Value::from(mode.as_str()));
            claim_data.insert("generation".into(), Value::from(1));
            emitter.emit(OpName::Claim, Some(&uid), claim_data, None)?;
            Ok(mode)
        },
    )
}

/// When a mixed write's lost acknowledgement is recovered by the next round's merge, the
/// unpublished flag is cleared and merged remote counts are saved before retiring older deferred
/// receipts; if that retirement fails, the attempt's own receipt stays on disk for retry.
#[test]
fn a_recovered_mixed_write_clears_unpublished_before_receipt_cleanup_fails() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "before"]).expect("an issue")["id"]);
    b.bead(["sync"]);
    let actor = actor(&a);
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "mixed"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let gate = Gate::new(&sandbox, "mixed-lost-ack-cleanup");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("push.reply=fail-reply;backoff={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");
    let older = write_older_receipt(&ws, &actor);

    let (result, met) = alongside(
        || mixed_set_and_claim(&ws, &actor, &signature, &key),
        |done| {
            // Replace the older receipt with a directory between rounds so retiring it fails
            // portably (even as root) during Recovery::check.
            gate.meet(done, || {
                std::fs::remove_file(&older).unwrap();
                std::fs::create_dir(&older).unwrap();
            })
        },
    );
    assert!(met.is_some(), "backoff gate reached");
    let error = result.expect_err("failing to retire older receipt returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        !ws.wrote(),
        "recovered push already published the sequential edit to the remote"
    );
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
    assert_eq!(glob_ending(&pending, ".command").len(), 1);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let mode = coordinated(
        &retry,
        &actor,
        NetworkMode::Online,
        None,
        &signature,
        |_, _| -> Result<Mode, Error> { panic!("retry must recognise accepted receipt") },
    )
    .expect("retry recognises accepted receipt");
    assert_eq!(mode, Mode::Online);
    assert!(retry.committed());
    assert!(!retry.wrote());
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}

/// Making `pending/` read-only during backoff after a lost push reply prevents unlinking the
/// confirmed pending `.json` twin, yet recovery must still record commitment and save the
/// completed merge's remote counts before returning `IO`.
#[test]
fn a_recovered_lost_acknowledgement_records_confirmation_when_pending_is_read_only() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "claimable"]).expect("an issue")["id"]);
    b.bead(["sync"]);
    let actor = actor(&a);
    let gate = Gate::new(&sandbox, "lost-ack-ro-pending");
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
    assert!(!ws.committed(), "fresh workspace starts uncommitted");

    let (result, met) = {
        let _restore = RestoreMode(pending.clone(), 0o700);
        alongside(
            || claim_command(&ws, &actor, &key),
            |done| {
                gate.meet(done, || {
                    assert!(
                        glob_ending(&claims, ".json").is_empty(),
                        "uncertain ownership-only push must not have confirmed locally yet"
                    );
                    std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500))
                        .unwrap();
                })
            },
        )
    };
    assert!(met.is_some(), "backoff gate reached");
    let error = result.expect_err("unlinking confirmed pending twin in read-only dir returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        ws.committed(),
        "lost-acknowledgement recovery must record commitment before unlinking pending twin"
    );
    assert!(!ws.wrote());
    assert_eq!(
        unpublished_count(&ws).expect("unpublished after read-only pending failure"),
        Some(Int::from(0)),
        "merged remote counts must be saved before unlinking confirmed pending twin"
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "bead info must not report the confirmed claim as unpublished"
    );
    assert_eq!(pending_files(&ws).len(), 1);
    assert_eq!(glob_ending(&pending, ".command").len(), 1);

    // Restoring `pending/` permissions lets a fresh retry recognise the accepted receipt and clean
    // up both the leftover pending `.json` twin and the `.command` receipt.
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
    assert!(pending_files(&retry).is_empty());
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert!(b.show(&key).get("claim").is_some());
}

/// For a mixed write whose push reply was lost, making `pending/` read-only during backoff must
/// still clear `ws.wrote()` and save the merged remote counts before failing on pending-twin
/// cleanup.
#[test]
fn a_recovered_mixed_write_clears_unpublished_when_pending_is_read_only() {
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "before"]).expect("an issue")["id"]);
    b.bead(["sync"]);
    let actor = actor(&a);
    let signature = write(
        &json!({"actor": (actor.value.clone()), "args": {"command": "mixed-ro"}, "request": null}),
        Format::SORTED_ASCII,
    )
    .unwrap();
    let gate = Gate::new(&sandbox, "mixed-lost-ack-ro-pending");
    let ws = workspace(
        &a,
        sandbox.origin(),
        &[(
            "BEAD_FAILPOINTS",
            &format!("push.reply=fail-reply;backoff={}", gate.action()),
        )],
    );
    let pending = ws.dir.join("pending");

    let (result, met) = {
        let _restore = RestoreMode(pending.clone(), 0o700);
        alongside(
            || mixed_set_and_claim(&ws, &actor, &signature, &key),
            |done| {
                gate.meet(done, || {
                    std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500))
                        .unwrap();
                })
            },
        )
    };
    assert!(met.is_some(), "backoff gate reached");
    let error = result.expect_err("unlinking confirmed pending twin in read-only dir returns IO");
    assert_eq!(error.code(), Code::Io);
    assert!(
        !ws.wrote(),
        "recovery must clear ws.wrote() before unlinking the confirmed pending twin"
    );
    assert_eq!(
        unpublished_count(&ws).expect("unpublished after mixed read-only pending failure"),
        Some(Int::from(0)),
        "merged remote counts must be saved before pending-twin cleanup fails"
    );
    assert!(
        a.bead(["info"]).expect("info").get("unpublished").is_none(),
        "bead info must see zero unpublished events once recovery saved remote counts"
    );
    assert_eq!(pending_files(&ws).len(), 1);

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let mode = coordinated(
        &retry,
        &actor,
        NetworkMode::Online,
        None,
        &signature,
        |_, _| -> Result<Mode, Error> { panic!("retry must recognise accepted receipt") },
    )
    .expect("retry recognises accepted receipt");
    assert_eq!(mode, Mode::Online);
    assert!(pending_files(&retry).is_empty());
    assert!(glob_ending(&pending, ".command").is_empty());
    b.bead(["sync"]);
    assert_eq!(text(&b.show(&key)["title"]), "after");
    assert!(b.show(&key).get("claim").is_some());
}

/// A fresh retry of an accepted claim whose confirmed pending `.json` twin, older receipt and a
/// malformed receipt are still in a read-only `pending/` must still record commitment and save the
/// completed merge's remote counts before returning `IO`, and finish cleanly once writable again.
#[test]
fn a_recognised_retry_records_confirmation_when_pending_is_read_only_with_twin_and_stale_receipts()
{
    if skipped_as_root("chmod 0500 on pending/ does not block unlink as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let failed = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    assert_eq!(
        claim_command(&failed, &actor, &key)
            .expect_err("after-confirm error leaves twin, receipt, and stale meta.json")
            .code(),
        Code::Io
    );
    assert_eq!(
        a.bead(["info"]).expect("info before retry")["unpublished"].as_i64(),
        Some(1)
    );
    let pending = failed.dir.join("pending");
    write_older_receipt(&failed, &actor);
    std::fs::write(
        pending.join("00000000-0000-7000-8000-000000000000.command"),
        b"[]",
    )
    .unwrap();

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let error = {
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _restore = RestoreMode(pending.clone(), 0o700);
        claim_command(&retry, &actor, &key).expect_err("cleanup in read-only pending/ returns IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert!(retry.committed());
    assert!(!retry.wrote());
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert_eq!(
        unpublished_count(&retry).expect("unpublished after read-only retry"),
        Some(Int::from(0))
    );
    assert!(a.bead(["info"]).expect("info").get("unpublished").is_none());

    let clean = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&clean, &actor, &key).expect("retry cleans up once pending/ is writable"),
        Mode::Online
    );
    assert!(pending_files(&clean).is_empty());
    assert!(glob_ending(&pending, ".command").is_empty());
}

/// If receipt classification fails on an unrelated unreadable `.command` file after the merge
/// verified a confirmed attempt, the verified pending `.json` twin is still removed so `bead show`
/// and `bead info` do not report a confirmed claim as unconfirmed, while both the original `IO`
/// error and the accepted `.command` receipt are preserved for retry.
#[test]
fn an_unreadable_receipt_still_drops_confirmed_pending_twins() {
    if skipped_as_root("chmod 0000 on a receipt does not block reads as root") {
        return;
    }
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = text(&a.bead(["create", "x"]).expect("an issue")["id"]);
    let actor = actor(&a);
    let failed = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.after-confirm=error(IO)")],
    );
    assert_eq!(
        claim_command(&failed, &actor, &key)
            .expect_err("after-confirm error leaves confirmed twin and receipt")
            .code(),
        Code::Io
    );
    let pending = failed.dir.join("pending");
    assert_eq!(pending_files(&failed).len(), 1);
    let accepted = glob_ending(&pending, ".command")[0].clone();

    let unreadable = pending.join("00000000-0000-7000-8000-000000000001.command");
    std::fs::write(&unreadable, b"{}").unwrap();

    let retry = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    let error = {
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestoreMode(unreadable.clone(), 0o600);
        claim_command(&retry, &actor, &key).expect_err("unreadable receipt returns IO")
    };
    assert_eq!(error.code(), Code::Io);
    assert_eq!(
        retry
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(
        pending_files(&retry).is_empty(),
        "verified pending .json twin must be removed even when receipt classification fails"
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
    assert!(
        accepted.exists(),
        "accepted receipt must be preserved for the next retry"
    );
    assert!(
        unreadable.exists(),
        "unreadable receipt must not be deleted"
    );

    // Once the unrelated unreadable receipt is cleared, retrying recognises the accepted receipt.
    std::fs::remove_file(&unreadable).unwrap();
    let clean = workspace(
        &a,
        sandbox.origin(),
        &[("BEAD_FAILPOINTS", "ownership.before-transaction=exit(97)")],
    );
    assert_eq!(
        claim_command(&clean, &actor, &key).expect("retry recognises preserved accepted receipt"),
        Mode::Online
    );
    assert!(clean.committed());
    assert_eq!(
        clean
            .settings
            .failpoints
            .hits("ownership.before-transaction"),
        0
    );
    assert!(glob_ending(&pending, ".command").is_empty());
}
