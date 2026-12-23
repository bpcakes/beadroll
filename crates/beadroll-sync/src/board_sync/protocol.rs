//! What a board exchange does and in which order, over effects that a store and its remote perform.
//!
//! An `Effects` method makes at most one durable write, so that the simulator can suspend or kill
//! an exchange between any two. `merge` and `fetch_failed` make several, and the simulator
//! suspends within them too. In production no effect suspends.

use std::collections::BTreeMap;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedState, SegmentDigest, UncertainPush};

use super::merge::BoardMergeResult;
use super::pull::{BoardPublication, ReconciledUncertain, SeededTip};
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult};
use crate::synchronise::{ROUNDS, Rebuild};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TipSource {
    Seeded,
    Fetched,
}

pub(super) struct RoundTip {
    pub(super) source: TipSource,
    pub(super) oid: Oid,
    pub(super) listing: Vec<TreeEntry>,
}

pub(super) struct ReadyPush {
    pub(super) attempt: UncertainPush,
    pub(super) prior: Option<UncertainPush>,
    pub(super) pushed: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SeedStanding {
    Consistent,
    Contradicted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LockBudget {
    Round,
    /// Bounded on its own and never cancelled, so an interrupted command still cleans up.
    Cleanup,
}

pub(super) trait Effects {
    type WsLock;
    type State;

    fn observe(&mut self, state: Option<&Self::State>);
    fn after_unlock(&mut self);
    fn warn(&mut self, message: String);

    async fn marker(&mut self) -> Result<Option<UncertainPush>, Error>;
    async fn reuse(&mut self, seed: SeededTip) -> Result<Option<RoundTip>, Error>;
    async fn ready_fetch(&mut self) -> Result<(), Error>;
    async fn mark_dirty(&mut self) -> Result<(), Error>;
    async fn fetch(&mut self) -> Result<RoundTip, Error>;
    async fn fetch_failed(&mut self, error: Error) -> Error;
    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error>;
    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult;
    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error>;
    async fn pause(&mut self, attempt: u32) -> Result<(), Error>;
    async fn rebuild(&mut self) -> Result<(), Error>;

    async fn lock(&mut self, budget: LockBudget) -> Result<Self::WsLock, Error>;
    async fn seed_standing(
        &mut self,
        lock: &Self::WsLock,
        listing: &[TreeEntry],
    ) -> Result<SeedStanding, Error>;
    async fn prune(&mut self, lock: &Self::WsLock, listing: &[TreeEntry]) -> Result<(), Error>;
    async fn merge(
        &mut self,
        lock: &Self::WsLock,
        round: &RoundTip,
    ) -> Result<BoardMergeResult, Error>;
    async fn record(
        &mut self,
        lock: &Self::WsLock,
        published: &PublishedState,
    ) -> Result<(), Error>;
    async fn clear_dirty(&mut self, lock: &Self::WsLock);
    async fn build(&mut self, lock: &Self::WsLock, tip: &Oid) -> Result<BoardBuiltTree, Error>;
    async fn validate(&mut self, lock: &Self::WsLock) -> Result<Self::State, Error>;
    async fn commit(
        &mut self,
        lock: &Self::WsLock,
        tip: &Oid,
        tree: &Oid,
        digests: BTreeMap<String, SegmentDigest>,
        merged: &BoardMergeResult,
    ) -> Result<(UncertainPush, i64), Error>;
    async fn write_marker(
        &mut self,
        lock: &Self::WsLock,
        push: &UncertainPush,
    ) -> Result<(), Error>;
    async fn clear_marker(&mut self, lock: &Self::WsLock) -> Result<(), Error>;
}

pub(super) enum Ended<S> {
    Unchanged {
        tip: Oid,
        state: S,
        attempts: u32,
    },
    Pushed {
        ready: Box<ReadyPush>,
        state: S,
        attempts: u32,
    },
    Failed {
        error: Error,
        publication: BoardPublication,
    },
    Refused(String),
    Uncertain(String),
    Contended,
}

impl<S> Ended<S> {
    pub(super) fn publication(&self) -> BoardPublication {
        match self {
            Self::Unchanged { .. } | Self::Pushed { .. } => BoardPublication::Confirmed,
            Self::Failed { publication, .. } => *publication,
            Self::Refused(_) | Self::Contended => BoardPublication::Unconfirmed,
            Self::Uncertain(_) => BoardPublication::Unknown,
        }
    }

    fn unconfirmed(error: Error) -> Self {
        Self::Failed {
            error,
            publication: BoardPublication::Unconfirmed,
        }
    }
}

enum Prepared<S> {
    Unchanged(Oid, S),
    Ready(Box<ReadyPush>, S),
    StaleSeed(Option<S>),
    Interrupted(Error),
    Failed(Error, Option<S>),
}

impl<S> Prepared<S> {
    fn state(&self) -> Option<&S> {
        match self {
            Self::Unchanged(_, state) | Self::Ready(_, state) => Some(state),
            Self::StaleSeed(state) | Self::Failed(_, state) => state.as_ref(),
            Self::Interrupted(_) => None,
        }
    }
}

/// Runs under transport.lock, which the caller holds throughout.
pub(super) async fn exchange<E: Effects>(
    on: &mut E,
    mut seeded: Option<SeededTip>,
) -> Ended<E::State> {
    let mut rebuild = Rebuild::Available;
    let mut attempts = 1;
    while attempts <= ROUNDS {
        let prepared = match prepare(on, seeded.take()).await {
            Ok(prepared) => prepared,
            Err(error) => Prepared::Failed(error, None),
        };
        // A retry can install a withdrawal and then fail before validation.
        // Invalidate the previous observation even if this round has no state.
        on.observe(prepared.state());
        let (ready, state) = match prepared {
            Prepared::Unchanged(tip, state) => {
                return Ended::Unchanged {
                    tip,
                    state,
                    attempts,
                };
            }
            Prepared::Ready(ready, state) => (ready, state),
            Prepared::StaleSeed(_) => continue,
            Prepared::Interrupted(error) => {
                return Ended::Failed {
                    error,
                    publication: BoardPublication::Confirmed,
                };
            }
            Prepared::Failed(error, state) => {
                drop(state);
                match rebuild_once(on, &mut rebuild, error).await {
                    Ok(()) => continue,
                    Err(error) => return Ended::unconfirmed(error),
                }
            }
        };
        // Outside ws.lock, so local writers append while the push is on its way.
        match on.push(&ready.attempt).await {
            BoardPushResult::Ok => {
                acknowledge(on, &ready).await;
                return Ended::Pushed {
                    ready,
                    state,
                    attempts,
                };
            }
            BoardPushResult::Rejected => {
                drop(state);
                withdraw(on, &ready, "rejected push").await;
                if let Err(error) = on.pause(attempts).await {
                    return Ended::unconfirmed(error);
                }
                attempts += 1;
            }
            BoardPushResult::Refused { message } => {
                withdraw(on, &ready, "refused push").await;
                return Ended::Refused(message);
            }
            BoardPushResult::Uncertain { error, message } => {
                return match error {
                    Some(error) => Ended::Failed {
                        error,
                        publication: BoardPublication::Unknown,
                    },
                    None => Ended::Uncertain(message),
                };
            }
            BoardPushResult::FailedBeforeStart(error) => {
                drop(state);
                withdraw(on, &ready, "failed push pre-start").await;
                if let Err(error) = rebuild_once(on, &mut rebuild, error).await {
                    return Ended::unconfirmed(error);
                }
            }
        }
    }
    Ended::Contended
}

async fn rebuild_once<E: Effects>(
    on: &mut E,
    rebuild: &mut Rebuild,
    error: Error,
) -> Result<(), Error> {
    if rebuild.consume_for_damage(&error) {
        on.rebuild().await
    } else {
        Err(error)
    }
}

async fn prepare<E: Effects>(
    on: &mut E,
    seeded: Option<SeededTip>,
) -> Result<Prepared<E::State>, Error> {
    let round = obtain_tip(on, seeded).await?;
    let earlier = on.reconcile(&round.oid).await?;
    if matches!(earlier, ReconciledUncertain::Stale) {
        return Err(Error::Store(beadroll_store::Error::Config(
            "board store has a stale or corrupt uncertain-push.json from a prior binding; run \
             `bead board rebind --force` to clear it"
                .to_owned(),
        )));
    }
    let prepared = prepare_under_ws_lock(on, round, earlier).await;
    on.after_unlock();
    prepared
}

async fn obtain_tip<E: Effects>(on: &mut E, seeded: Option<SeededTip>) -> Result<RoundTip, Error> {
    // An earlier push of unknown fate has to be judged against the remote as it is now.
    if let Some(seed) = seeded
        && matches!(on.marker().await, Ok(None))
        && let Some(round) = on.reuse(seed).await?
    {
        return Ok(round);
    }
    match fetch(on).await {
        Ok(round) => Ok(round),
        Err(error) => Err(on.fetch_failed(error).await),
    }
}

async fn fetch<E: Effects>(on: &mut E) -> Result<RoundTip, Error> {
    on.ready_fetch().await?;
    // Marked before git may move the local ref, and cleared only once meta.json records the tip.
    on.mark_dirty().await?;
    on.fetch().await
}

async fn prepare_under_ws_lock<E: Effects>(
    on: &mut E,
    round: RoundTip,
    earlier: ReconciledUncertain,
) -> Result<Prepared<E::State>, Error> {
    let lock = on.lock(LockBudget::Round).await?;
    match round.source {
        TipSource::Fetched => on.prune(&lock, &round.listing).await?,
        TipSource::Seeded => {
            let standing = on.seed_standing(&lock, &round.listing).await?;
            if standing == SeedStanding::Contradicted {
                return Ok(Prepared::StaleSeed(None));
            }
        }
    }
    let merged = on.merge(&lock, &round).await?;
    if round.source == TipSource::Fetched {
        // Before validation or push, so that a refused push after the remote was restored from a
        // backup never leaves obsolete digests authorizing a safe forget.
        on.record(&lock, &merged.published_state).await?;
        on.clear_dirty(&lock).await;
    }
    let built = on.build(&lock, &round.oid).await?;
    let state = match on.validate(&lock).await {
        Ok(state) => state,
        Err(error)
            if error.interrupted()
                && round.source == TipSource::Fetched
                && matches!(built, BoardBuiltTree::Unchanged) =>
        {
            let _ = clear_settled(on, &lock, &earlier).await;
            return Ok(Prepared::Interrupted(error));
        }
        Err(error) => return Err(error),
    };
    if let Err(error) = clear_settled(on, &lock, &earlier).await {
        return Ok(Prepared::Failed(error, Some(state)));
    }
    let BoardBuiltTree::Changed { tree, digests } = built else {
        return Ok(match round.source {
            // The remote may have moved since the seed was fetched: only a fetch confirms a no-op.
            TipSource::Seeded => Prepared::StaleSeed(Some(state)),
            TipSource::Fetched => Prepared::Unchanged(round.oid, state),
        });
    };
    let prior = match earlier {
        ReconciledUncertain::StillInFlight(prior) => Some(prior),
        _ => None,
    };
    let committed = on.commit(&lock, &round.oid, &tree, digests, &merged).await;
    let recorded = match committed {
        Ok((attempt, pushed)) => on.write_marker(&lock, &attempt).await.map(|()| ReadyPush {
            attempt,
            prior,
            pushed,
        }),
        Err(error) => Err(error),
    };
    Ok(match recorded {
        Ok(ready) => Prepared::Ready(Box::new(ready), state),
        Err(error) => Prepared::Failed(error, Some(state)),
    })
}

async fn clear_settled<E: Effects>(
    on: &mut E,
    lock: &E::WsLock,
    earlier: &ReconciledUncertain,
) -> Result<(), Error> {
    match earlier {
        ReconciledUncertain::AcceptedClear(settled)
        | ReconciledUncertain::DisplacedClear(settled) => {
            replace_marker(on, lock, settled, None).await
        }
        _ => Ok(()),
    }
}

async fn replace_marker<E: Effects>(
    on: &mut E,
    lock: &E::WsLock,
    expected: &UncertainPush,
    replacement: Option<&UncertainPush>,
) -> Result<(), Error> {
    if on.marker().await?.as_ref() != Some(expected) {
        return Ok(());
    }
    match replacement {
        Some(replacement) => on.write_marker(lock, replacement).await,
        None => on.clear_marker(lock).await,
    }
}

/// The remote accepted the push, so nothing that fails here takes its confirmation back.
async fn acknowledge<E: Effects>(on: &mut E, ready: &ReadyPush) {
    if let Err(error) = on.keep_pushed(&ready.attempt).await {
        on.warn(format!(
            "push was accepted by remote, but updating local refs/beads/remote failed: {error}"
        ));
    }
    if let Err(error) = record_accepted(on, &ready.attempt).await {
        on.warn(format!(
            "push was accepted by remote, but updating local board metadata failed: {error}"
        ));
    }
}

async fn record_accepted<E: Effects>(on: &mut E, attempt: &UncertainPush) -> Result<(), Error> {
    let lock = on.lock(LockBudget::Cleanup).await?;
    on.clear_marker(&lock).await?;
    on.record(&lock, &attempt.commit_published).await?;
    on.clear_dirty(&lock).await;
    Ok(())
}

/// Puts back the marker of an earlier push still on its way: a transient `[remote rejected]`
/// (ref lock contention, an unpacker error) does not prove that the remote tip moved past it.
async fn withdraw<E: Effects>(on: &mut E, ready: &ReadyPush, context: &str) {
    let withdrawn = async {
        let lock = on.lock(LockBudget::Cleanup).await?;
        replace_marker(on, &lock, &ready.attempt, ready.prior.as_ref()).await
    }
    .await;
    if let Err(error) = withdrawn {
        on.warn(format!(
            "failed to update uncertain-push.json after {context}: {error}"
        ));
    }
}
