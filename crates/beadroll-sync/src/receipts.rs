use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_core::event::BLOCKS;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::Journal;
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_git::IoError;
use beadroll_store::{
    Actor, Workspace, dir_entries, ensure_pending_writable, has_suffix, json_text, layout,
    load_journal_strict_into, pending_files, receipt_files, remove,
};

mod order;

use crate::error::Error;
use crate::tx::Deferred;
pub(crate) use order::{Order, Place};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Receipt {
    /// Not of this actor, or its attempt is still pending.
    Elsewhere,
    /// Of the same command.
    Same,
    /// No command is recognized by it, or none that asks now.
    Other,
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::Elsewhere);
            }
            Err(error) => return Err(IoError::at(&error, path).into()),
        };
        let recorded = json_text(&data).ok();
        let is_object = matches!(recorded, Some(Value::Object(_)));
        let by = recorded.as_ref().and_then(|receipt| receipt.get("actor"));
        if is_object && (!actor.writable || by != Some(&actor.value)) {
            return Ok(Self::Elsewhere);
        }
        let twin = path.with_extension("json");
        if is_there(&twin)? && !confirmed_pending.iter().any(|confirmed| confirmed == &twin) {
            return Ok(Self::Elsewhere);
        }
        Ok(match is_object && data == signature.as_bytes() {
            true => Self::Same,
            false => Self::Other,
        })
    }
}

/// The attempts that a replica has on record as accepted.
struct OnRecord(PathBuf);

impl OnRecord {
    fn of(ws: &Workspace, replica: ReplicaId) -> Self {
        Self(ws.events_dir.join(replica.as_str()).join(layout::CLAIMS))
    }

    fn attempt(&self, receipt: &Path) -> PathBuf {
        let name = receipt.with_extension("json");
        self.0.join(name.file_name().unwrap_or_default())
    }

    fn ids(&self) -> Result<BTreeSet<EventId>, Error> {
        let files = dir_entries(&self.0)?;
        let attempts = files.iter().filter(|path| has_suffix(path, ".json"));
        Ok(attempts.filter_map(|path| file_id(path)).collect())
    }

    fn accepted_here(&self, ws: &Workspace, receipt: &Path) -> Result<bool, Error> {
        if is_there(&self.attempt(receipt))? {
            return Ok(true);
        }
        // Receipts have no replica in their filename. Replacing replica.json must not
        // turn an accepted command into a fresh one, even after sync removed its twin.
        for dir in dir_entries(&ws.events_dir)? {
            let Some(writer) = dir
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(ReplicaId::parse)
            else {
                continue;
            };
            let attempt = Self::of(ws, writer).attempt(receipt);
            if is_there(&attempt)? {
                return Err(Error::InvalidAcceptedAttempt(format!(
                    "the matching attempt belongs to another machine identity ({})",
                    attempt.display()
                )));
            }
        }
        Ok(false)
    }
}

fn is_there(path: &Path) -> Result<bool, Error> {
    Ok(path
        .try_exists()
        .map_err(|error| IoError::at(&error, path))?)
}

fn file_id(path: &Path) -> Option<EventId> {
    EventId::parse(path.file_stem()?.to_str()?)
}

#[derive(Default)]
pub(crate) struct ReceiptFiles(Vec<PathBuf>);

impl ReceiptFiles {
    pub(crate) fn retire(self) -> Result<(), Error> {
        self.0.iter().try_for_each(|receipt| remove(receipt))?;
        Ok(())
    }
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
        remove(&self.receipt).map_err(|error| Error::from(error).after_acceptance())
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
    pub(crate) id: EventId,
    pub(crate) events: Vec<EventId>,
    accepted: PathBuf,
    attempt: PathBuf,
    obsolete: ReceiptFiles,
}

impl RecognizedRetry {
    pub(crate) fn read(self) -> Result<(Accepted, ReceiptFiles), Error> {
        let events = read_validated_attempt(&self.attempt)?;
        Ok((Accepted::new(events, self.accepted), self.obsolete))
    }

    #[cfg(test)]
    pub(crate) fn finish(self) -> Result<Accepted, Error> {
        let (accepted, obsolete) = self.read()?;
        obsolete.retire()?;
        Ok(accepted)
    }
}

pub(crate) enum Settlement {
    New {
        /// Obsolete once the command that asked has succeeded.
        superseded: ReceiptFiles,
    },
    Accepted(RecognizedRetry),
}

pub(crate) fn settle(
    ws: &Workspace,
    replica: ReplicaId,
    actor: &Actor,
    signature: &str,
    confirmed_pending: &[PathBuf],
    recognized: Option<EventId>,
    deferred: &Deferred,
) -> Result<Settlement, Error> {
    let on_record = OnRecord::of(ws, replica);
    let (mut repeated, mut others) = (Vec::new(), Vec::new());
    for path in receipt_files(ws)? {
        match Receipt::read(actor, &path, signature, confirmed_pending)? {
            Receipt::Elsewhere => {}
            Receipt::Same if on_record.accepted_here(ws, &path)? => repeated.push(path),
            Receipt::Same | Receipt::Other => others.push(path),
        }
    }
    let attempts: Vec<PathBuf> = repeated
        .iter()
        .map(|path| on_record.attempt(path))
        .collect();
    let mut gap = None;
    let mut placed = Vec::new();
    let mut last_events = Vec::new();
    // A command that repeats no accepted one is new, whatever came last.
    if !repeated.is_empty() || recognized.is_some() {
        let mut journal = deferred.hold_any(Journal::new());
        load_journal_strict_into(ws, &mut journal)?;
        let pending = pending_files(ws)?;
        let elsewhere = pending
            .iter()
            .filter(|path| !confirmed_pending.contains(path));
        let order = Order::of(
            journal.settled_view(),
            replica,
            &actor.value,
            &on_record.ids()?,
            &elsewhere.filter_map(|path| file_id(path)).collect(),
        );
        placed = order.repeated(repeated, recognized, |path| file_id(path))?;
        gap = order.gap;
        last_events = order.last_events;
    }
    match judge(placed, others) {
        Judged::Recognized { accepted, obsolete } => Ok(Settlement::Accepted(RecognizedRetry {
            id: file_id(&accepted).ok_or_else(|| unordered(gap))?,
            events: last_events,
            attempt: on_record.attempt(&accepted),
            accepted,
            obsolete: ReceiptFiles(obsolete),
        })),
        Judged::New { superseded } => Ok(Settlement::New {
            superseded: ReceiptFiles(superseded),
        }),
        Judged::Unordered => {
            // If what it repeats is itself damaged, that is what to look at.
            let mut damaged = attempts.iter().map(|path| read_validated_attempt(path));
            let damaged = damaged.find_map(Result::err);
            Err(damaged.unwrap_or_else(|| unordered(gap)))
        }
    }
}

fn unordered(gap: Option<EventId>) -> Error {
    let hidden = gap.map_or(String::new(), |gap| {
        format!(" (event {gap} is missing or damaged)")
    });
    let unknown = Error::InvalidAcceptedAttempt(format!(
        "the journal cannot confirm that this command was your last accepted write{hidden}"
    ));
    Error::WithHint {
        source: Box::new(unknown),
        hint: "run `bead claims` to see what you hold; after any other write of yours, such as a \
               comment, this command runs anew"
            .to_owned(),
    }
}

/// What an actor's earlier receipts mean to its next command.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Judged<N> {
    /// It repeats what the actor did last.
    Recognized { accepted: N, obsolete: Vec<N> },
    New {
        /// Obsolete once the command has succeeded.
        superseded: Vec<N>,
    },
    /// It repeats something that may or may not be what the actor did last.
    Unordered,
}

/// `repeated` are the receipts of the same command that was accepted before. Whether one answers
/// depends on the journal alone, so no other receipt has to be there, or whole.
pub(crate) fn judge<N>(repeated: Vec<(N, Place)>, mut others: Vec<N>) -> Judged<N> {
    let mut last = None;
    for (receipt, place) in repeated {
        match place {
            Place::Last => last = Some(receipt),
            Place::Followed => others.push(receipt),
            Place::Unknown => return Judged::Unordered,
        }
    }
    match last {
        Some(accepted) => Judged::Recognized {
            accepted,
            obsolete: others,
        },
        None => Judged::New { superseded: others },
    }
}

/// Those of an actor that writes to the journal. One that cannot be read stays, but it cannot
/// answer any more, since that write came after it.
pub(crate) fn actor_receipts(ws: &Workspace, actor: &Value) -> Result<ReceiptFiles, Error> {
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
    Ok(ReceiptFiles(matched))
}

#[cfg(test)]
mod tests;
