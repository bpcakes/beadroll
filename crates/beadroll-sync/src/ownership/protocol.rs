//! What a command that changes ownership does and in which order, over effects that a store and
//! its remote perform.
//!
//! The simulator can suspend or kill a command between any two effects, so each makes at most one
//! durable write. `merge`, `prepare` and those that remove files make several, and the simulator
//! suspends within them too. In production no effect suspends.

use std::ops::ControlFlow;

use beadroll_core::id::EventId;
use beadroll_git::{Oid, PushOutcome};

use crate::error::Error;
use crate::link::PublishFailure;
use crate::synchronise::{ROUNDS, Rebuild};

/// Why a command ended without an answer.
#[derive(Debug)]
pub(super) enum Stopped<R> {
    Failed(Error),
    /// By its own decision, on what the remote then had.
    Declined(R),
}

impl<R> From<Error> for Stopped<R> {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// What the receipts of earlier commands say of this one.
pub(super) enum Settlement<E: Effects + ?Sized> {
    /// It ran before, and the remote accepted that attempt.
    Accepted { id: EventId, retry: E::Retry },
    New {
        /// Receipts that this command makes obsolete once it succeeds.
        superseded: E::Receipts,
    },
}

/// Whether the remote is known to have accepted what the command asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Known {
    Nothing,
    Accepted,
    /// A rejected standing fence can outlive the receipt that identified this attempt.
    Recognized(EventId),
}

pub(super) enum Done<E: Effects + ?Sized> {
    /// There was nothing to attempt.
    Built(E::Answer),
    /// The receipt stays until the answer has been given, or nothing would know the command again.
    Confirmed {
        answer: E::Answer,
        events: E::Events,
        attempt: E::Attempt,
    },
    Recognized(E::Accepted),
}

pub(super) trait Effects {
    /// The lock of the store, with what may only be dropped after it.
    type Lock;
    type Merged<'l>;
    /// What the command decided to write.
    type Change<'l>;
    type Swept;
    type Answer;
    type Refusal;
    /// The files of one attempt.
    type Attempt;
    /// What an accepted attempt did.
    type Events;
    type Receipts;
    type Retry;
    type Accepted;

    fn is_accepted(
        &self,
        attempt: &Self::Attempt,
        merged: &Self::Merged<'_>,
    ) -> Result<bool, Error>;
    fn is_empty(&self, swept: &Self::Swept) -> bool;
    fn changes_ownership(&self, change: &Self::Change<'_>) -> bool;

    fn refused(&self) -> Error;
    fn refused_attempt(&self) -> Error;
    fn refused_standing(&self) -> Error;
    fn unresolved(&self) -> Error;
    fn unresolved_standing(&self) -> Error;
    fn contended(&self) -> Error;

    async fn lock(&mut self) -> Result<Self::Lock, Error>;
    async fn fetch(&mut self, lock: &Self::Lock) -> Result<Option<Oid>, Error>;
    async fn merge<'l>(
        &mut self,
        lock: &'l Self::Lock,
        tip: Option<&Oid>,
    ) -> Result<Self::Merged<'l>, Error>;
    async fn settle_receipts(
        &mut self,
        lock: &Self::Lock,
        merged: &Self::Merged<'_>,
        recognized: Option<EventId>,
    ) -> Result<Settlement<Self>, Error>;
    /// Removes the pending files of attempts that the merge found accepted.
    async fn drop_accepted_pending(
        &mut self,
        lock: &Self::Lock,
        merged: &Self::Merged<'_>,
    ) -> Result<(), Error>;
    async fn retire(&mut self, lock: &Self::Lock, receipts: Self::Receipts) -> Result<(), Error>;

    /// The attempts still pending, which may or may not have been accepted since, even if their
    /// files are damaged.
    async fn sweep(&mut self, lock: &Self::Lock) -> Result<Self::Swept, Error>;
    /// Whether any attempt is still pending in the store, even one that is damaged.
    async fn has_pending(&mut self, lock: &Self::Lock) -> Result<bool, Error>;
    /// Publishes the fetched version anew, just as it is, so that no earlier push can land.
    async fn fence_off(&mut self, lock: &Self::Lock, tip: &Oid) -> Result<PushOutcome, Error>;
    /// Publishes what the store has, even without a change, so that no earlier push can land.
    async fn fence(
        &mut self,
        lock: &Self::Lock,
        tip: Option<&Oid>,
        merged: &Self::Merged<'_>,
    ) -> Result<PushOutcome, Error>;
    async fn drop_swept(&mut self, lock: &Self::Lock, swept: Self::Swept) -> Result<(), Error>;

    async fn decide<'l>(
        &mut self,
        lock: &'l Self::Lock,
        merged: Self::Merged<'l>,
    ) -> Result<(Self::Answer, Self::Change<'l>), Stopped<Self::Refusal>>;
    /// Appends what needs no answer from the remote.
    async fn append(
        &mut self,
        lock: &Self::Lock,
        change: &mut Self::Change<'_>,
    ) -> Result<(), Error>;
    /// Writes the receipt and then the pending file, before anything is sent.
    async fn prepare(
        &mut self,
        lock: &Self::Lock,
        change: &Self::Change<'_>,
    ) -> Result<Self::Attempt, Error>;
    async fn publish(
        &mut self,
        lock: &Self::Lock,
        tip: Option<&Oid>,
        change: &Self::Change<'_>,
    ) -> Result<PushOutcome, PublishFailure>;
    /// Removes the receipt and then the pending file of an attempt that will never land.
    async fn drop_unlanded(
        &mut self,
        lock: &Self::Lock,
        attempt: Self::Attempt,
    ) -> Result<(), Error>;

    async fn confirm(&mut self, lock: &Self::Lock, change: &Self::Change<'_>) -> Result<(), Error>;
    fn events(
        &self,
        change: &Self::Change<'_>,
        attempt: &Self::Attempt,
    ) -> Result<Self::Events, Error>;
    async fn remove_pending(
        &mut self,
        lock: &Self::Lock,
        attempt: &Self::Attempt,
    ) -> Result<(), Error>;

    /// Notes what the remote is known to have. No answer depends on these, so none can fail.
    async fn note_fetched(&mut self, lock: &Self::Lock);
    async fn note_accepted(&mut self, lock: &Self::Lock, merged: &Self::Merged<'_>);
    async fn note_published(&mut self, lock: &Self::Lock);

    /// Read without the lock, since an accepted attempt never changes.
    async fn read_accepted(&mut self, attempt: &Self::Attempt) -> Result<Self::Events, Error>;
    async fn read_retry(&mut self, retry: Self::Retry) -> Result<ReadRetry<Self>, Error>;

    async fn rebuild(&mut self, lock: &Self::Lock) -> Result<(), Error>;
    async fn pause(&mut self, round: u32) -> Result<(), Error>;
}

pub(super) struct ReadRetry<E: Effects + ?Sized> {
    pub(super) accepted: E::Accepted,
    pub(super) obsolete: E::Receipts,
}

/// An attempt that has files, and what to answer if the remote accepts it.
struct Attempted<E: Effects + ?Sized> {
    attempt: E::Attempt,
    answer: E::Answer,
    superseded: E::Receipts,
}

enum Round<E: Effects + ?Sized> {
    Done(Done<E>),
    /// Accepted, but what it did has to be read before its files go.
    Landed(Attempted<E>),
    Recognized(E::Retry),
    Again,
}

enum Settled<E: Effects + ?Sized> {
    Clear { superseded: E::Receipts },
    Ended(Round<E>),
}

/// Whatever fails once the command is known to be accepted, the error says so.
pub(super) async fn coordinate<E: Effects>(on: &mut E) -> Result<Done<E>, Stopped<E::Refusal>> {
    let mut known = Known::Nothing;
    match rounds(on, &mut known).await {
        Err(Stopped::Failed(error)) if known != Known::Nothing => {
            Err(error.after_acceptance().into())
        }
        ended => ended,
    }
}

async fn rounds<E: Effects>(on: &mut E, known: &mut Known) -> Result<Done<E>, Stopped<E::Refusal>> {
    let mut uncertain = None;
    let mut rebuild = Rebuild::Available;
    for number in 1..=ROUNDS {
        match round(on, &mut uncertain, known).await {
            Ok(Round::Done(done)) => return Ok(done),
            Ok(Round::Landed(landed)) => {
                let events = on.read_accepted(&landed.attempt).await?;
                let lock = on.lock().await?;
                return Ok(retire(on, &lock, landed, events).await?);
            }
            Ok(Round::Recognized(retry)) => {
                let ReadRetry { accepted, obsolete } = on.read_retry(retry).await?;
                let lock = on.lock().await?;
                on.retire(&lock, obsolete).await?;
                return Ok(Done::Recognized(accepted));
            }
            Ok(Round::Again) => on.pause(number).await?,
            Err(Stopped::Failed(error)) if rebuild.consume_for_damage(&error) => {
                let lock = on.lock().await?;
                on.rebuild(&lock).await?;
            }
            Err(stopped) => return Err(stopped),
        }
    }
    Err(on.contended().into())
}

async fn round<E: Effects>(
    on: &mut E,
    uncertain: &mut Option<Attempted<E>>,
    known: &mut Known,
) -> Result<Round<E>, Stopped<E::Refusal>> {
    let lock = on.lock().await?;
    let tip = on.fetch(&lock).await?;
    let merged = on.merge(&lock, tip.as_ref()).await?;
    let superseded = match settle(on, &lock, tip.as_ref(), &merged, uncertain, known).await? {
        Settled::Clear { superseded } => superseded,
        Settled::Ended(round) => return Ok(round),
    };
    let (answer, mut change) = match on.decide(&lock, merged).await {
        Ok(decided) => decided,
        Err(stopped) => {
            if matches!(stopped, Stopped::Declined(_)) {
                on.note_fetched(&lock).await;
            }
            return Err(stopped);
        }
    };
    on.append(&lock, &mut change).await?;
    if !on.changes_ownership(&change) {
        on.note_fetched(&lock).await;
        on.retire(&lock, superseded).await?;
        return Ok(Round::Done(Done::Built(answer)));
    }
    let attempted = Attempted {
        attempt: on.prepare(&lock, &change).await?,
        answer,
        superseded,
    };
    match on.publish(&lock, tip.as_ref(), &change).await {
        // Another round finds out whether it landed, or makes sure that it cannot any more.
        Ok(PushOutcome::Uncertain) => {
            *uncertain = Some(attempted);
            Ok(Round::Again)
        }
        Err(PublishFailure::AfterPushStarted(error)) => Err(error.into()),
        Ok(PushOutcome::Ok) => Ok(accepted(on, &lock, &change, attempted, known).await?),
        Ok(PushOutcome::Rejected) => {
            on.drop_unlanded(&lock, attempted.attempt).await?;
            Ok(Round::Again)
        }
        Ok(PushOutcome::Refused) => {
            on.drop_unlanded(&lock, attempted.attempt).await?;
            Err(on.refused_attempt().into())
        }
        Err(PublishFailure::BeforePush(error)) => {
            on.drop_unlanded(&lock, attempted.attempt).await?;
            Err(error.into())
        }
    }
}

async fn accepted<E: Effects>(
    on: &mut E,
    lock: &E::Lock,
    change: &E::Change<'_>,
    attempted: Attempted<E>,
    known: &mut Known,
) -> Result<Round<E>, Error> {
    // Its own error says that the attempt was accepted, and what is to be done.
    on.confirm(lock, change).await?;
    *known = Known::Accepted;
    let events = on.events(change, &attempted.attempt)?;
    let done = retire(on, lock, attempted, events).await?;
    on.note_published(lock).await;
    Ok(Round::Done(done))
}

/// Finds out what became of earlier attempts, this command's own among them, before it decides
/// anything new.
async fn settle<E: Effects>(
    on: &mut E,
    lock: &E::Lock,
    tip: Option<&Oid>,
    merged: &E::Merged<'_>,
    uncertain: &mut Option<Attempted<E>>,
    known: &mut Known,
) -> Result<Settled<E>, Error> {
    if let Some(sent) = uncertain.as_ref()
        && on.is_accepted(&sent.attempt, merged)?
    {
        *known = Known::Accepted;
        on.note_accepted(lock, merged).await;
        on.drop_accepted_pending(lock, merged).await?;
        let stands = stands(on, lock, tip).await?.is_continue();
        return Ok(Settled::Ended(match uncertain.take_if(|_| stands) {
            Some(landed) => Round::Landed(landed),
            None => Round::Again,
        }));
    }
    let recognized = match *known {
        Known::Recognized(id) => Some(id),
        Known::Nothing | Known::Accepted => None,
    };
    let superseded = match on.settle_receipts(lock, merged, recognized).await {
        Ok(Settlement::Accepted { id, retry }) => {
            *known = Known::Recognized(id);
            on.note_accepted(lock, merged).await;
            on.drop_accepted_pending(lock, merged).await?;
            return Ok(Settled::Ended(match stands(on, lock, tip).await? {
                ControlFlow::Continue(()) => Round::Recognized(retry),
                ControlFlow::Break(()) => Round::Again,
            }));
        }
        Ok(Settlement::New { superseded }) => {
            *known = Known::Nothing;
            on.drop_accepted_pending(lock, merged).await?;
            superseded
        }
        Err(error) => {
            let _ = on.drop_accepted_pending(lock, merged).await;
            return Err(error);
        }
    };
    let swept = on.sweep(lock).await?;
    if !on.is_empty(&swept) {
        // An attempt that the tip lacks may still be on its way. Only a fence proves that it
        // cannot land after its files are gone.
        let outcome = on.fence(lock, tip, merged).await?;
        if fenced(on, outcome)?.is_break() {
            return Ok(Settled::Ended(Round::Again));
        }
        on.note_published(lock).await;
        on.drop_swept(lock, swept).await?;
    }
    *uncertain = None;
    Ok(Settled::Clear { superseded })
}

/// Makes sure that what was accepted cannot be undone any more by a push that this store sent
/// earlier, for whomever. It answers for the past, so it leaves alone what others may still ask
/// for, and publishes nothing of the store.
async fn stands<E: Effects>(
    on: &mut E,
    lock: &E::Lock,
    tip: Option<&Oid>,
) -> Result<ControlFlow<()>, Error> {
    let outcome = match tip {
        Some(tip) if on.has_pending(lock).await? => on.fence_off(lock, tip).await?,
        _ => PushOutcome::Ok,
    };
    match outcome {
        PushOutcome::Ok => Ok(ControlFlow::Continue(())),
        PushOutcome::Rejected => Ok(ControlFlow::Break(())),
        PushOutcome::Refused => Err(on.refused_standing()),
        PushOutcome::Uncertain => Err(on.unresolved_standing()),
    }
}

/// Whether the round goes on after a fence, or another one is needed.
fn fenced<E: Effects>(on: &E, outcome: PushOutcome) -> Result<ControlFlow<()>, Error> {
    match outcome {
        PushOutcome::Ok => Ok(ControlFlow::Continue(())),
        PushOutcome::Rejected => Ok(ControlFlow::Break(())),
        PushOutcome::Refused => Err(on.refused()),
        PushOutcome::Uncertain => Err(on.unresolved()),
    }
}

/// Clears away the files of an attempt that is on record as accepted.
async fn retire<E: Effects>(
    on: &mut E,
    lock: &E::Lock,
    attempted: Attempted<E>,
    events: E::Events,
) -> Result<Done<E>, Error> {
    let Attempted {
        attempt,
        answer,
        superseded,
    } = attempted;
    on.remove_pending(lock, &attempt).await?;
    on.retire(lock, superseded).await?;
    Ok(Done::Confirmed {
        answer,
        events,
        attempt,
    })
}
