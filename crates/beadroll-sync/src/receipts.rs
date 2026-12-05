//! Receipt retirement is distinct from attempt settlement: sync keeps accepted receipts so a
//! retry can recognise them. A new successful command retires its actor's older requests.

use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_git::IoError;
use beadroll_store::{
    Actor, Workspace, json_text, layout, read, read_attempt, receipt_files, remove,
};

use crate::error::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Receipt {
    /// Gone since it was listed: nothing to settle or remove.
    Gone,
    Malformed,
    Foreign,
    Pending,
    Settled,
}

impl Receipt {
    /// What the receipt at `path` is to `actor`. One that cannot be read is an error, never
    /// junk: under the lock it is a receipt a retry may need, as `sweep_pending` keeps its attempt.
    /// Any twin already confirmed by this round's merge (`confirmed_pending`) counts as settled
    /// even before its pending `.json` file is unlinked.
    fn read(actor: &Actor, path: &Path, confirmed_pending: &[PathBuf]) -> Result<Self, Error> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Gone),
            Err(error) => return Err(IoError::at(&error, path).into()),
        };
        let Ok(Value::Object(recorded)) = json_text(&data) else {
            return Ok(Self::Malformed);
        };
        // An actor containing invalid UTF-8 cannot have written a receipt.
        if !actor.writable || recorded.get("actor") != Some(&actor.value) {
            return Ok(Self::Foreign);
        }
        let twin = path.with_extension("json");
        if twin.exists() && !confirmed_pending.iter().any(|confirmed| confirmed == &twin) {
            return Ok(Self::Pending);
        }
        Ok(Self::Settled)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Acceptance {
    Accepted,
    Unaccepted,
}

impl Acceptance {
    fn read(claims: &Path, path: &Path) -> Self {
        let name = path.with_extension("json");
        if claims.join(name.file_name().unwrap_or_default()).exists() {
            Self::Accepted
        } else {
            Self::Unaccepted
        }
    }

    fn retirement(
        self,
        path: &Path,
        latest: Option<&Path>,
        signature: &str,
    ) -> Result<Retirement, Error> {
        if latest.is_some_and(|latest| path.file_name() < latest.file_name()) {
            Ok(Retirement::Now)
        } else if self == Self::Accepted && read(path)? == signature.as_bytes() {
            Ok(Retirement::Recognized)
        } else {
            Ok(Retirement::AfterSuccess)
        }
    }
}

enum Retirement {
    Now,
    Recognized,
    AfterSuccess,
}

#[derive(Default)]
pub(crate) struct RetireAfterSuccess(Vec<PathBuf>);

impl RetireAfterSuccess {
    pub(crate) fn retire(self) -> Result<(), Error> {
        forget(&self.0)
    }
}

/// What a coordinated command does with the receipt of an attempt the remote accepted, once that
/// attempt counts here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Receipts {
    /// Retire it at once: a repeat of the command finds what it asked for done already.
    Retire,
    /// Keep it until the caller has answered ([`Accepted::retire`]): a repeat of the command would
    /// choose again (`claim --next`) or answer that nothing changed (`takeover`), so until the
    /// answer is out it has to recognise the attempt.
    UntilAnswered,
}

/// An attempt the remote accepted whose command's receipt is kept until the command has answered
/// ([`Receipts::UntilAnswered`]): until then, a repeat of the command recognises the attempt and
/// answers with it instead of making another.
#[derive(Debug)]
pub struct Accepted {
    /// The attempt file, `events/<machine>/claims/<id>.json`.
    attempt: PathBuf,
    /// The receipt, `pending/<id>.command`.
    receipt: PathBuf,
}

impl Accepted {
    pub(crate) fn new(attempt: PathBuf, receipt: PathBuf) -> Accepted {
        Accepted { attempt, receipt }
    }

    /// The attempt's events, as replay reads them: none when its file cannot be read.
    pub fn events(&self) -> Vec<Value> {
        read_attempt(&self.attempt, None)
    }

    /// Retires the receipt, the command's answer delivered: a repeat is a new command.
    pub fn retire(self) -> Result<(), Error> {
        remove(&self.receipt)?;
        Ok(())
    }
}

/// An accepted retry recognised from its receipt; retires malformed, older, and newer unaccepted
/// settled receipts first so a cleanup failure leaves the matching accepted receipt on disk for
/// the next retry.
pub(crate) struct RecognizedRetry {
    accepted: PathBuf,
    attempt: PathBuf,
    retire: Vec<PathBuf>,
}

impl RecognizedRetry {
    /// Retires the other receipts, then the matching one, unless `receipts` keeps it until the
    /// command has answered: then it is handed back with its attempt.
    pub(crate) fn finish(self, receipts: Receipts) -> Result<Option<Accepted>, Error> {
        forget(&self.retire)?;
        match receipts {
            Receipts::Retire => {
                remove(&self.accepted)?;
                Ok(None)
            }
            Receipts::UntilAnswered => Ok(Some(Accepted::new(self.attempt, self.accepted))),
        }
    }
}

/// Settled receipts when no accepted receipt matched this request: stale receipts (malformed or
/// superseded by a newer accepted receipt) are retired before building, while the rest stay on
/// disk until the new command succeeds.
pub(crate) struct NewCommandReceipts {
    retire_now: Vec<PathBuf>,
    retire_after: RetireAfterSuccess,
}

impl NewCommandReceipts {
    pub(crate) fn retire_stale(self) -> Result<RetireAfterSuccess, Error> {
        forget(&self.retire_now)?;
        Ok(self.retire_after)
    }
}

/// Result of classifying this actor's receipts before building a coordinated command.
pub(crate) enum Settlement {
    /// No accepted receipt matched; remove stale receipts before building, and defer the rest
    /// until this command succeeds.
    New(NewCommandReceipts),
    /// An earlier run of this exact command was already accepted.
    Accepted(RecognizedRetry),
}

/// Classifies receipts under the store lock without deleting any files, so the caller can record
/// commitment and remote publication counts on [`Settlement::Accepted`] before any fallible
/// unlink. [`RecognizedRetry::finish`] retires malformed, older and newer unaccepted receipts
/// before removing the matching accepted receipt last; [`NewCommandReceipts::retire_stale`]
/// removes malformed and superseded receipts before building a new command.
pub(crate) fn settle(
    ws: &Workspace,
    replica: &str,
    actor: &Actor,
    signature: &str,
    confirmed_pending: &[PathBuf],
) -> Result<Settlement, Error> {
    let mut retire_now = Vec::new();
    let mut settled = Vec::new();
    for path in receipt_files(ws) {
        let receipt = Receipt::read(actor, &path, confirmed_pending)?;
        match receipt {
            Receipt::Malformed => retire_now.push(path),
            Receipt::Gone | Receipt::Foreign | Receipt::Pending => {}
            Receipt::Settled => settled.push(path),
        }
    }
    let claims = ws.events_dir.join(replica).join(layout::CLAIMS);
    let settled: Vec<_> = settled
        .into_iter()
        .map(|path| {
            let acceptance = Acceptance::read(&claims, &path);
            (path, acceptance)
        })
        .collect();
    // Names are attempt ids (UUIDv7), so this is time order within this actor's receipts.
    let latest = settled
        .iter()
        .rev()
        .find(|(_, receipt)| *receipt == Acceptance::Accepted)
        .map(|(path, _)| path.as_path());
    let mut recognized = None;
    let mut retire_after = RetireAfterSuccess::default();
    for (path, receipt) in &settled {
        match receipt.retirement(path, latest, signature)? {
            Retirement::Now => retire_now.push(path.clone()),
            Retirement::Recognized => recognized = Some(path.clone()),
            Retirement::AfterSuccess => retire_after.0.push(path.clone()),
        }
    }
    Ok(match recognized {
        Some(accepted) => {
            retire_now.extend(retire_after.0);
            // the attempt it answers for, as `Acceptance::read` found it accepted
            let name = accepted.with_extension("json");
            let attempt = claims.join(name.file_name().unwrap_or_default());
            Settlement::Accepted(RecognizedRetry {
                accepted,
                attempt,
                retire: retire_now,
            })
        }
        None => Settlement::New(NewCommandReceipts {
            retire_now,
            retire_after,
        }),
    })
}

/// Removes these receipts: the actor has moved on from them.
fn forget(receipts: &[PathBuf]) -> Result<(), Error> {
    receipts.iter().try_for_each(|receipt| remove(receipt))?;
    Ok(())
}

/// A later command of this actor went through: the receipts that would answer a repeat of an
/// earlier command go. Attempts still pending stay for sync to settle.
pub(crate) fn forget_receipts(ws: &Workspace, actor: &Value) -> Result<(), Error> {
    for receipt in receipt_files(ws) {
        let Ok(data) = std::fs::read(&receipt) else {
            continue;
        };
        let Ok(Value::Object(recorded)) = json_text(&data) else {
            continue;
        };
        if recorded.get("actor") == Some(actor) {
            remove(&receipt)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    use beadroll_core::code::Code;
    use beadroll_core::json::{Format, Object, write};
    use beadroll_store::{Actor, Settings, Workspace, layout};
    use beadroll_test_support::{Sandbox, built_bead, json};

    use super::{Receipts, Settlement, settle};

    /// Retiring newer unaccepted receipts must happen before deleting the matching accepted
    /// receipt: if cleanup fails, the matching receipt remains on disk so a retry still recognises
    /// the accepted command instead of entering the transaction builder again.
    #[test]
    fn a_recognised_retry_keeps_its_accepted_receipt_when_retiring_newer_receipts_fails() {
        let sandbox = Sandbox::new(built_bead());
        let home = sandbox.root().join("home");
        let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
        let settings = Arc::new(
            Settings::from_process(
                vars,
                None,
                sandbox.root().as_os_str().to_owned(),
                sandbox.root().to_path_buf(),
                &|_| None,
            )
            .unwrap(),
        );
        let ws = Workspace::new(settings, "receipt-order", None, None, Object::new()).unwrap();
        let replica = "aaaa0001";
        let actor = Actor::writable(json!({"agent": "codex", "thread": "retry-order"}));
        let signature = write(
            &json!({"actor": (actor.value.clone()), "args": {"command": "claim"}, "request": null}),
            Format::SORTED_ASCII,
        )
        .unwrap();
        let accepted_id = "0190a8a2-5e9a-7000-8000-000000000001";
        let newer_id = "ffffffff-ffff-7fff-8fff-ffffffffffff";
        let claims = ws.events_dir.join(replica).join(layout::CLAIMS);
        let pending = ws.dir.join("pending");
        std::fs::create_dir_all(&claims).unwrap();
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::write(claims.join(format!("{accepted_id}.json")), b"{}\n").unwrap();
        let accepted = pending.join(format!("{accepted_id}.command"));
        let newer = pending.join(format!("{newer_id}.command"));
        std::fs::write(&accepted, signature.as_bytes()).unwrap();
        std::fs::write(&newer, signature.as_bytes()).unwrap();

        let Settlement::Accepted(recognized) = settle(&ws, replica, &actor, &signature, &[])
            .expect("settle recognises accepted receipt")
        else {
            panic!("expected Settlement::Accepted");
        };
        assert!(
            accepted.exists(),
            "settle must keep the matching accepted receipt on disk until cleanup finishes"
        );

        // Replacing the newer receipt with a directory makes `remove_file` fail portably, even as
        // root, simulating an immutable newer receipt.
        std::fs::remove_file(&newer).unwrap();
        std::fs::create_dir(&newer).unwrap();
        let error = recognized
            .finish(Receipts::Retire)
            .expect_err("failing to retire newer receipt returns IO");
        assert_eq!(error.code(), Code::Io);
        assert!(
            accepted.exists(),
            "matching accepted receipt must survive a failed cleanup of newer receipts"
        );

        // Once the newer receipt can be removed, the next identical retry still recognises the
        // accepted command and cleans up the matching receipt.
        std::fs::remove_dir(&newer).unwrap();
        let Settlement::Accepted(recognized_again) =
            settle(&ws, replica, &actor, &signature, &[]).expect("retry still recognises receipt")
        else {
            panic!("expected Settlement::Accepted on retry");
        };
        (recognized_again.finish(Receipts::Retire)).expect("cleanup succeeds");
        assert!(!accepted.exists());
    }
}
