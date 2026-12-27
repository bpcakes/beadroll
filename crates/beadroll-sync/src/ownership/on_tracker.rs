use std::collections::HashMap;
use std::ffi::OsStr;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::Object;
use beadroll_core::projection::Projection;
use beadroll_git::{ObjectKind, Oid, PushOutcome, object_id};
use beadroll_store::{
    Actor, PublicationState, Sourced, Workspace, WorkspaceLock, encode_events, pending_files,
    remove,
};

use super::attempt::{AttemptFiles, confirm};
use super::protocol::{Effects, ReadRetry, Settlement, Stopped};
use super::{
    Mode, contended, note_fetched_for, note_published, note_remote_published_with,
    refused_standing, unresolved, unresolved_standing,
};
use crate::PublishMode;
use crate::error::Error;
use crate::link::{Link, Merged, PublishFailure};
use crate::receipts::{
    self, Accepted, AttemptEvent, ReceiptFiles, RecognizedRetry, read_validated_attempt,
};
use crate::synchronise::{pause, refused, refused_attempt, require_tracker};
use crate::tx::{Deferred, DeferredGuard, PreparedWrite, Spent, SweptPending, Tx};

/// The lock is released before what was deferred under it is dropped.
pub(super) struct Held<'w> {
    lock: WorkspaceLock<'w>,
    deferred: Deferred,
}

pub(super) struct Change<'l> {
    prepared: PreparedWrite<'l>,
    retained: DeferredGuard<'l, Spent>,
    appended: bool,
}

/// A command on the store of a tracker, with the remote that decides on ownership.
pub(super) struct OnTracker<'w, B> {
    pub(super) ws: &'w Workspace,
    pub(super) link: Link<'w>,
    pub(super) replica: ReplicaId,
    pub(super) actor: &'w Actor,
    pub(super) named: Option<&'w OsStr>,
    pub(super) signature: &'w str,
    pub(super) build: B,
    /// How much the remote had of each journal file when it was last fetched.
    pub(super) fetched: HashMap<String, usize>,
    /// How much of each the version has that was last sent. It is counted before, since nothing
    /// that fails later may keep an accepted version from being noted.
    pub(super) sent: Object,
    /// What we sent, even if another command settles or damages the pending file during backoff.
    pub(super) uncertain: Vec<u8>,
}

impl<B> OnTracker<'_, B> {
    /// A push that was sent may have landed, whatever then kept its answer away.
    fn uncertain_once_sent(
        &mut self,
        published: Result<PushOutcome, PublishFailure>,
    ) -> Result<PushOutcome, PublishFailure> {
        match published {
            Err(PublishFailure::AfterPushStarted(error)) if !error.interrupted() => {
                self.link.last_error = error.to_string();
                Ok(PushOutcome::Uncertain)
            }
            published => published,
        }
    }
}

impl<'w, T, E, B> Effects for OnTracker<'w, B>
where
    B: FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
{
    type Lock = Held<'w>;
    type Merged<'l> = Merged<'l>;
    type Change<'l> = Change<'l>;
    type Swept = SweptPending;
    type Answer = T;
    type Refusal = E;
    type Attempt = AttemptFiles;
    type Events = Vec<AttemptEvent>;
    type Receipts = ReceiptFiles;
    type Retry = RecognizedRetry;
    type Accepted = Accepted;

    fn is_accepted(&self, attempt: &AttemptFiles, merged: &Merged<'_>) -> Result<bool, Error> {
        let Some(listed) = self.link.listed_attempt(&attempt.confirmed) else {
            return Ok(false);
        };
        if object_id(ObjectKind::Blob, &self.uncertain, listed.format()) != *listed {
            return Err(Error::InvalidAcceptedAttempt(format!(
                "the remote attempt at {} differs from the one sent",
                attempt.confirmed.display()
            )));
        }
        merged.require_sent_applied(&self.uncertain)?;
        Ok(true)
    }

    fn is_empty(&self, swept: &SweptPending) -> bool {
        swept.is_empty()
    }

    fn changes_ownership(&self, change: &Self::Change<'_>) -> bool {
        !change.prepared.ownership.is_empty()
    }

    fn refused(&self) -> Error {
        refused(&self.link)
    }

    fn refused_attempt(&self) -> Error {
        refused_attempt(&self.link)
    }

    fn refused_standing(&self) -> Error {
        refused_standing(&self.link)
    }

    fn unresolved(&self) -> Error {
        unresolved(&self.link)
    }

    fn unresolved_standing(&self) -> Error {
        unresolved_standing(&self.link)
    }

    fn contended(&self) -> Error {
        contended(&self.link)
    }

    async fn lock(&mut self) -> Result<Held<'w>, Error> {
        Ok(Held {
            lock: self.ws.lock()?,
            deferred: Deferred::new(),
        })
    }

    async fn fetch(&mut self, _lock: &Held<'w>) -> Result<Option<Oid>, Error> {
        self.link.fetch()
    }

    async fn merge<'l>(
        &mut self,
        lock: &'l Held<'w>,
        tip: Option<&Oid>,
    ) -> Result<Merged<'l>, Error> {
        self.link.merge_from(tip, &lock.deferred)
    }

    async fn settle_receipts(
        &mut self,
        lock: &Held<'w>,
        merged: &Self::Merged<'_>,
        recognized: Option<EventId>,
    ) -> Result<Settlement<Self>, Error> {
        let settled = receipts::settle(
            self.ws,
            self.replica,
            self.actor,
            self.signature,
            &merged.facts.confirmed_pending,
            recognized,
            &lock.deferred,
        )?;
        Ok(match settled {
            receipts::Settlement::Accepted(retry) => {
                merged.require_applied(&retry.events)?;
                Settlement::Accepted {
                    id: retry.id,
                    retry,
                }
            }
            receipts::Settlement::New { superseded } => Settlement::New { superseded },
        })
    }

    async fn drop_accepted_pending(
        &mut self,
        _lock: &Held<'w>,
        merged: &Self::Merged<'_>,
    ) -> Result<(), Error> {
        merged.drop_confirmed_pending()
    }

    async fn retire(&mut self, _lock: &Held<'w>, receipts: ReceiptFiles) -> Result<(), Error> {
        receipts.retire()
    }

    async fn sweep(&mut self, lock: &Held<'w>) -> Result<SweptPending, Error> {
        SweptPending::read(&lock.lock)
    }

    async fn has_pending(&mut self, _lock: &Held<'w>) -> Result<bool, Error> {
        Ok(!pending_files(self.ws)?.is_empty())
    }

    async fn fence_off(&mut self, _lock: &Held<'w>, tip: &Oid) -> Result<PushOutcome, Error> {
        let published = self.link.publish_again(tip);
        Ok(self.uncertain_once_sent(published)?)
    }

    async fn fence(
        &mut self,
        lock: &Held<'w>,
        tip: Option<&Oid>,
        merged: &Self::Merged<'_>,
    ) -> Result<PushOutcome, Error> {
        require_tracker(&lock.lock, &self.link, tip)?;
        self.sent = self.link.published_counts(None)?;
        let projection = merged.state.as_ref().map(Sourced::projection);
        let deferred = Some(&lock.deferred);
        let fence = PublishMode::Fence;
        let outcome =
            (self.link).publish_with_projection(tip, "fence", None, fence, projection, deferred)?;
        if outcome == PushOutcome::Ok {
            self.ws.set_wrote(PublicationState::Published);
        }
        Ok(outcome)
    }

    async fn drop_swept(&mut self, _lock: &Held<'w>, swept: SweptPending) -> Result<(), Error> {
        swept.drop_files()
    }

    async fn decide<'l>(
        &mut self,
        lock: &'l Held<'w>,
        mut merged: Merged<'l>,
    ) -> Result<(T, Change<'l>), Stopped<E>> {
        let fetched = std::mem::take(&mut merged.facts.remote_counts);
        drop(
            lock.deferred
                .hold_owned(std::mem::replace(&mut self.fetched, fetched)),
        );
        let failpoints = &self.ws.settings.failpoints;
        failpoints.hit("ownership.before-transaction");
        let mut tx = Tx::on_merged(self.ws, self.actor, merged, &lock.deferred)?;
        let answer = (self.build)(&mut tx, Mode::Online).map_err(Stopped::Declined)?;
        let (prepared, retained) = tx.prepare(&lock.deferred);
        let change = Change {
            prepared,
            retained,
            appended: false,
        };
        Ok((answer, change))
    }

    async fn append(
        &mut self,
        _lock: &Held<'w>,
        change: &mut Self::Change<'_>,
    ) -> Result<(), Error> {
        change.appended = change.prepared.append(self.ws)?;
        if change.appended {
            self.ws.set_wrote(PublicationState::Unpublished);
        }
        Ok(())
    }

    async fn prepare(
        &mut self,
        _lock: &Held<'w>,
        change: &Self::Change<'_>,
    ) -> Result<AttemptFiles, Error> {
        AttemptFiles::prepare(self.ws, &change.prepared.ownership, self.signature)
    }

    async fn publish(
        &mut self,
        lock: &Held<'w>,
        tip: Option<&Oid>,
        change: &Self::Change<'_>,
    ) -> Result<PushOutcome, PublishFailure> {
        let failpoints = &self.ws.settings.failpoints;
        failpoints.hit("ownership.before-publish");
        failpoints.hit("claim.before-push");
        let payload = change.prepared.ownership.payload()?;
        let accepted = payload.confirmed(self.ws);
        self.sent = self.link.published_counts(Some(accepted.path()))?;
        let projection: Option<&Projection> = (!change.appended)
            .then(|| {
                change
                    .retained
                    .as_ref()
                    .and_then(Spent::unmodified_projection)
            })
            .flatten();
        let published = self.link.publish_with_projection(
            tip,
            "claim",
            Some(payload),
            PublishMode::IfChanged,
            projection,
            Some(&lock.deferred),
        );
        let outcome = self.uncertain_once_sent(published)?;
        match outcome {
            PushOutcome::Ok => self.ws.set_wrote(PublicationState::Published),
            PushOutcome::Uncertain => {
                self.uncertain = encode_events(payload.events())
                    .map_err(|error| PublishFailure::AfterPushStarted(error.into()))?;
            }
            PushOutcome::Rejected | PushOutcome::Refused => {}
        }
        Ok(outcome)
    }

    async fn drop_unlanded(
        &mut self,
        _lock: &Held<'w>,
        attempt: AttemptFiles,
    ) -> Result<(), Error> {
        attempt.drop_unlanded()
    }

    async fn confirm(&mut self, _lock: &Held<'w>, change: &Self::Change<'_>) -> Result<(), Error> {
        confirm(self.ws, &change.prepared.ownership)
    }

    fn events(
        &self,
        change: &Self::Change<'_>,
        attempt: &AttemptFiles,
    ) -> Result<Vec<AttemptEvent>, Error> {
        attempt.events_of(&change.prepared.ownership)
    }

    async fn remove_pending(
        &mut self,
        _lock: &Held<'w>,
        attempt: &AttemptFiles,
    ) -> Result<(), Error> {
        Ok(remove(&attempt.pending)?)
    }

    async fn note_fetched(&mut self, _lock: &Held<'w>) {
        note_fetched_for(self.ws, self.link.sync_meta(), self.named, &self.fetched);
    }

    async fn note_accepted(&mut self, _lock: &Held<'w>, merged: &Self::Merged<'_>) {
        self.ws.record_commit();
        let counts = &merged.facts.remote_counts;
        note_remote_published_with(self.ws, self.link.sync_meta(), counts);
    }

    async fn note_published(&mut self, _lock: &Held<'w>) {
        let sent = std::mem::take(&mut self.sent);
        note_published(self.ws, self.link.sync_meta(), sent);
    }

    async fn read_accepted(&mut self, attempt: &AttemptFiles) -> Result<Vec<AttemptEvent>, Error> {
        read_validated_attempt(&attempt.confirmed)
    }

    async fn read_retry(&mut self, retry: RecognizedRetry) -> Result<ReadRetry<Self>, Error> {
        let (accepted, obsolete) = retry.read()?;
        Ok(ReadRetry { accepted, obsolete })
    }

    async fn rebuild(&mut self, _lock: &Held<'w>) -> Result<(), Error> {
        self.link.rebuild()
    }

    async fn pause(&mut self, round: u32) -> Result<(), Error> {
        pause(round, &self.ws.settings)
    }
}
