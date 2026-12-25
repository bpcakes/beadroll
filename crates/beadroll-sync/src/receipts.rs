use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_core::event::BLOCKS;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{Journal, SettledJournal};
use beadroll_core::json::Value;
use beadroll_core::op::OpName;
use beadroll_git::IoError;
use beadroll_store::{
    Actor, Workspace, ensure_pending_writable, json_text, layout, load_journal_strict_into,
    receipt_files, remove,
};

use crate::error::Error;
use crate::tx::Deferred;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignatureMatch {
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
        if is_there(&twin)? && !confirmed_pending.iter().any(|confirmed| confirmed == &twin) {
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
pub(crate) enum Acceptance {
    Unaccepted,
    Accepted,
    /// Accepted, and so was an attempt that its actor made later.
    Outdated,
}

impl Acceptance {
    fn read(claims: &Path, path: &Path) -> Result<Self, Error> {
        let name = path.with_extension("json");
        let accepted = is_there(&claims.join(name.file_name().unwrap_or_default()))?;
        Ok(if accepted {
            Self::Accepted
        } else {
            Self::Unaccepted
        })
    }
}

fn is_there(path: &Path) -> Result<bool, Error> {
    Ok(path
        .try_exists()
        .map_err(|error| IoError::at(&error, path))?)
}

fn attempt_id(receipt: &Path) -> Option<EventId> {
    EventId::parse(receipt.file_stem()?.to_str()?)
}

/// In which order an actor made its accepted attempts. Their names do not tell, since a clock may
/// go back, but each one's causes hold all that its store could read then.
pub(crate) struct Order {
    /// Those known to have been made before another of them.
    outdated: BTreeSet<EventId>,
    /// An event without trustworthy causes, which may be why another is not known to be.
    gap: Option<EventId>,
}

impl Order {
    pub(crate) fn of(journal: SettledJournal<'_>, accepted: &BTreeSet<EventId>) -> Self {
        let invalid = journal.invalid().iter().filter_map(|found| found.event);
        let quarantined = journal.quarantined().keys().copied();
        let doubtful: HashSet<EventId> = invalid.chain(quarantined).collect();
        let mut gap = None;
        let mut causes = |id: EventId| {
            let event = journal.event(id);
            if event.is_none() || doubtful.contains(&id) {
                gap.get_or_insert(id);
            }
            event.map_or(Vec::new(), |event| event.deps().to_vec())
        };
        let mut waiting: Vec<EventId> = accepted.iter().flat_map(|id| causes(*id)).collect();
        let mut seen = HashSet::new();
        while let Some(id) = waiting.pop() {
            if seen.insert(id) {
                waiting.extend(causes(id));
            }
        }
        let outdated = accepted.iter().filter(|id| seen.contains(id));
        Order {
            outdated: outdated.copied().collect(),
            gap,
        }
    }

    pub(crate) fn acceptance(&self, accepted: EventId) -> Acceptance {
        if self.outdated.contains(&accepted) {
            Acceptance::Outdated
        } else {
            Acceptance::Accepted
        }
    }
}

#[derive(Default)]
pub(crate) struct ReceiptFiles(Vec<PathBuf>);

impl ReceiptFiles {
    pub(crate) fn retire(self) -> Result<(), Error> {
        forget(&self.0)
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
        obsolete: ReceiptFiles,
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
    deferred: &Deferred,
) -> Result<Settlement, Error> {
    let mut obsolete = ReceiptFiles::default();
    let claims = ws.events_dir.join(replica.as_str()).join(layout::CLAIMS);
    let mut settled = Vec::new();
    let mut accepted = BTreeSet::new();
    for path in receipt_files(ws)? {
        match Receipt::read(actor, &path, signature, confirmed_pending)? {
            Receipt::Malformed => obsolete.0.push(path),
            Receipt::Gone | Receipt::Foreign | Receipt::Pending => {}
            Receipt::Settled(matched) => {
                let acceptance = Acceptance::read(&claims, &path)?;
                if acceptance == Acceptance::Accepted {
                    accepted.extend(attempt_id(&path));
                }
                settled.push((path, matched, acceptance));
            }
        }
    }
    let mut gap = None;
    if depends_on_order(&settled) {
        let mut journal = deferred.hold_any(Journal::new());
        load_journal_strict_into(ws, &mut journal)?;
        let order = Order::of(journal.settled_view(), &accepted);
        for (path, _, acceptance) in &mut settled {
            if let Some(id) = attempt_id(path).filter(|id| accepted.contains(id)) {
                *acceptance = order.acceptance(id);
            }
        }
        gap = order.gap;
    }
    match judge(settled) {
        Judged::Recognized {
            accepted,
            obsolete: unaccepted,
        } => {
            obsolete.0.extend(unaccepted);
            let name = accepted.with_extension("json");
            let attempt = claims.join(name.file_name().unwrap_or_default());
            Ok(Settlement::Accepted(RecognizedRetry {
                accepted,
                attempt,
                obsolete,
            }))
        }
        Judged::New {
            obsolete: outdated,
            superseded,
        } => {
            obsolete.0.extend(outdated);
            Ok(Settlement::New {
                obsolete,
                superseded: ReceiptFiles(superseded),
            })
        }
        Judged::Unordered => Err(unordered(gap)),
    }
}

fn unordered(gap: Option<EventId>) -> Error {
    let hidden = gap.map_or(String::new(), |gap| {
        format!(" (event {gap} is missing or damaged)")
    });
    let unknown = Error::InvalidAcceptedAttempt(format!(
        "this command was accepted before, but so was another one, and nothing tells which came \
         last{hidden}"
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
    /// It repeats this one.
    Recognized { accepted: N, obsolete: Vec<N> },
    New {
        obsolete: Vec<N>,
        /// Obsolete once the command has succeeded.
        superseded: Vec<N>,
    },
    /// It repeats one, but is not known to have come after another.
    Unordered,
}

/// Whether it matters in which order the accepted attempts were made. A command that repeats none
/// of them is new, whichever came last.
pub(crate) fn depends_on_order<N>(settled: &[(N, SignatureMatch, Acceptance)]) -> bool {
    let mut accepted = settled
        .iter()
        .filter(|(_, _, acceptance)| *acceptance == Acceptance::Accepted);
    let repeated = |(_, matched, _): &_| *matched == SignatureMatch::Matches;
    accepted.clone().count() > 1 && accepted.any(repeated)
}

/// Judges receipts that have no pending attempt any more, given in the order of their names.
pub(crate) fn judge<N>(settled: Vec<(N, SignatureMatch, Acceptance)>) -> Judged<N> {
    let mut recognized = None;
    let (mut unaccepted, mut obsolete, mut superseded) = (Vec::new(), Vec::new(), Vec::new());
    for (receipt, matched, acceptance) in settled {
        match (acceptance, matched) {
            (Acceptance::Unaccepted, _) => unaccepted.push(receipt),
            (Acceptance::Outdated, _) => obsolete.push(receipt),
            // If several match, and none is known to be the last, their names decide.
            (Acceptance::Accepted, SignatureMatch::Matches) => recognized = Some(receipt),
            (Acceptance::Accepted, SignatureMatch::Other) => superseded.push(receipt),
        }
    }
    match recognized {
        Some(_) if !superseded.is_empty() => Judged::Unordered,
        Some(accepted) => {
            obsolete.append(&mut unaccepted);
            Judged::Recognized { accepted, obsolete }
        }
        None => {
            superseded.append(&mut unaccepted);
            Judged::New {
                obsolete,
                superseded,
            }
        }
    }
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
