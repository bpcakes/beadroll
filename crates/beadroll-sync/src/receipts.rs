use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_core::event::BLOCKS;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_git::IoError;
use beadroll_store::{
    Actor, Workspace, ensure_pending_writable, json_text, layout, receipt_files, remove,
};

use crate::error::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignatureMatch {
    Matches,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Receipt {
    Gone,
    Malformed,
    Foreign,
    Pending,
    Settled(SignatureMatch),
}

impl Receipt {
    fn read(
        actor: &Actor,
        path: &Path,
        signature: &str,
        confirmed_pending: &[PathBuf],
    ) -> Result<Self, Error> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Gone),
            Err(error) => return Err(IoError::at(&error, path).into()),
        };
        let Ok(Value::Object(recorded)) = json_text(&data) else {
            return Ok(Self::Malformed);
        };
        if !actor.writable || recorded.get("actor") != Some(&actor.value) {
            return Ok(Self::Foreign);
        }
        let twin = path.with_extension("json");
        if twin.exists() && !confirmed_pending.iter().any(|confirmed| confirmed == &twin) {
            return Ok(Self::Pending);
        }
        let matched = if data == signature.as_bytes() {
            SignatureMatch::Matches
        } else {
            SignatureMatch::Other
        };
        Ok(Self::Settled(matched))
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

    fn retirement(self, path: &Path, matched: SignatureMatch, latest: Option<&Path>) -> Retirement {
        if latest.is_some_and(|latest| path.file_name() < latest.file_name()) {
            Retirement::Now
        } else if self == Self::Accepted && matched == SignatureMatch::Matches {
            Retirement::Recognized
        } else {
            Retirement::AfterSuccess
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Receipts {
    KeepRecognized,
    UntilAnswered,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptDep {
    pub to: EventId,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptEvent {
    pub id: EventId,
    pub op: OpName,
    pub issue: EventId,
    pub dep: Option<AttemptDep>,
}

pub(crate) fn attempt_dep(op: OpName, data: Option<&Value>) -> Option<AttemptDep> {
    if op != OpName::DepAdd {
        return None;
    }
    let data = data?;
    let to = data
        .get("to")
        .and_then(Value::as_str)
        .and_then(EventId::parse)?;
    let kind = data
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
        .unwrap_or(BLOCKS)
        .to_owned();
    Some(AttemptDep { to, kind })
}

#[derive(Debug)]
pub struct Accepted {
    events: Vec<AttemptEvent>,
    receipt: PathBuf,
}

impl Accepted {
    pub(crate) fn new(events: Vec<AttemptEvent>, receipt: PathBuf) -> Accepted {
        Accepted { events, receipt }
    }

    pub fn events(&self) -> &[AttemptEvent] {
        &self.events
    }

    pub fn retire(self) -> Result<(), Error> {
        remove(&self.receipt)?;
        Ok(())
    }
}

fn summarize_events(events: Vec<Value>, origin: &str) -> Result<Vec<AttemptEvent>, Error> {
    if events.is_empty() {
        return Err(Error::InvalidAcceptedAttempt(format!(
            "the accepted attempt is empty ({origin})"
        )));
    }
    let mut summary = Vec::with_capacity(events.len());
    for event in events {
        let Some(id) = event
            .get("id")
            .and_then(Value::as_str)
            .and_then(EventId::parse)
        else {
            return Err(Error::InvalidAcceptedAttempt(format!(
                "the accepted attempt has an event without a valid id ({origin})"
            )));
        };
        let Some(op) = event
            .get("op")
            .and_then(Value::as_str)
            .and_then(OpName::from_name)
        else {
            return Err(Error::InvalidAcceptedAttempt(format!(
                "the accepted attempt has an unknown operation ({origin})"
            )));
        };
        if op == OpName::Init {
            continue;
        }
        let Some(issue) = event
            .get("issue")
            .and_then(Value::as_str)
            .and_then(EventId::parse)
        else {
            return Err(Error::InvalidAcceptedAttempt(format!(
                "the accepted attempt has an event without a valid issue UID ({origin})"
            )));
        };
        let dep = attempt_dep(op, event.get("data"));
        summary.push(AttemptEvent { id, op, issue, dep });
    }
    if summary.is_empty() {
        return Err(Error::InvalidAcceptedAttempt(format!(
            "the accepted attempt names no issue ({origin})"
        )));
    }
    Ok(summary)
}

pub(crate) fn read_validated_attempt(path: &Path) -> Result<Vec<AttemptEvent>, Error> {
    let data = std::fs::read(path).map_err(|error| IoError::at(&error, path))?;
    let origin = path.display().to_string();
    let mut problems = Vec::new();
    let events = beadroll_core::journal::read_attempt(&data, &origin, Some(&mut problems));
    if let Some(problem) = problems.first() {
        return Err(Error::InvalidAcceptedAttempt(format!(
            "the accepted attempt could not be read ({}: {})",
            problem.origin, problem.problem
        )));
    }
    let expected_id = path
        .file_stem()
        .and_then(OsStr::to_str)
        .and_then(EventId::parse);
    let first_id = events
        .first()
        .and_then(|event| event.get("id"))
        .and_then(Value::as_str)
        .and_then(EventId::parse);
    if expected_id.is_none() || first_id != expected_id {
        return Err(Error::InvalidAcceptedAttempt(format!(
            "the accepted attempt does not match its receipt filename ({origin})"
        )));
    }
    summarize_events(events, &origin)
}

pub(crate) struct RecognizedRetry {
    accepted: PathBuf,
    attempt: PathBuf,
    retire: Vec<PathBuf>,
}

pub(crate) struct ValidatedRetry {
    accepted: PathBuf,
    events: Vec<AttemptEvent>,
    retire: Vec<PathBuf>,
}

impl RecognizedRetry {
    pub(crate) fn validate(self) -> Result<ValidatedRetry, Error> {
        let events = read_validated_attempt(&self.attempt)?;
        Ok(ValidatedRetry {
            accepted: self.accepted,
            events,
            retire: self.retire,
        })
    }

    #[cfg(test)]
    pub(crate) fn finish(self) -> Result<Accepted, Error> {
        self.validate()?.retire()
    }
}

impl ValidatedRetry {
    pub(crate) fn retire(self) -> Result<Accepted, Error> {
        forget(&self.retire)?;
        Ok(Accepted::new(self.events, self.accepted))
    }
}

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

pub(crate) enum Settlement {
    New(NewCommandReceipts),
    Accepted(RecognizedRetry),
}

pub(crate) fn settle(
    ws: &Workspace,
    replica: ReplicaId,
    actor: &Actor,
    signature: &str,
    confirmed_pending: &[PathBuf],
) -> Result<Settlement, Error> {
    let mut retire_now = Vec::new();
    let mut settled = Vec::new();
    for path in receipt_files(ws)? {
        let receipt = Receipt::read(actor, &path, signature, confirmed_pending)?;
        match receipt {
            Receipt::Malformed => retire_now.push(path),
            Receipt::Gone | Receipt::Foreign | Receipt::Pending => {}
            Receipt::Settled(matched) => settled.push((path, matched)),
        }
    }
    let claims = ws.events_dir.join(replica.as_str()).join(layout::CLAIMS);
    let settled: Vec<_> = settled
        .into_iter()
        .map(|(path, matched)| {
            let acceptance = Acceptance::read(&claims, &path);
            (path, matched, acceptance)
        })
        .collect();
    let latest = settled
        .iter()
        .rev()
        .find(|(_, _, receipt)| *receipt == Acceptance::Accepted)
        .map(|(path, _, _)| path.as_path());
    let mut recognized = None;
    let mut retire_after = RetireAfterSuccess::default();
    for (path, matched, receipt) in &settled {
        match receipt.retirement(path, *matched, latest) {
            Retirement::Now => retire_now.push(path.clone()),
            Retirement::Recognized => recognized = Some(path.clone()),
            Retirement::AfterSuccess => retire_after.0.push(path.clone()),
        }
    }
    Ok(match recognized {
        Some(accepted) => {
            retire_now.extend(retire_after.0);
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

fn forget(receipts: &[PathBuf]) -> Result<(), Error> {
    receipts.iter().try_for_each(|receipt| remove(receipt))?;
    Ok(())
}

pub(crate) fn matching_actor_receipts(
    ws: &Workspace,
    actor: &Value,
) -> Result<Vec<PathBuf>, Error> {
    let mut matched = Vec::new();
    for receipt in receipt_files(ws)? {
        let Ok(data) = std::fs::read(&receipt) else {
            continue;
        };
        let Ok(Value::Object(recorded)) = json_text(&data) else {
            continue;
        };
        if recorded.get("actor") == Some(actor) {
            matched.push(receipt);
        }
    }
    if !matched.is_empty() {
        ensure_pending_writable(ws)?;
    }
    Ok(matched)
}

pub(crate) fn retire_actor_receipts(receipts: &[PathBuf]) -> Result<(), Error> {
    forget(receipts)
}

#[cfg(test)]
mod tests;
