use std::sync::Arc;

use beadroll_git::{Deadline, Oid};
use beadroll_store::{BoardBinding, BoardMeta, BoardStore, PublishedState, UncertainPush};

use super::BoardValidator;
use super::ack::{
    AckCtx, TipChange, build_published_state, clear_push_uncertain, finish_push_ok,
    finish_unchanged, prune_contradicted_published_state, seed_contradicts_published_state,
};
use super::merge::{BoardMergeAcc, count_newly_pushed_lines, merge_board_segments};
use super::probe::utc_now;
use super::pull::{
    BoardPublication, ReconciledUncertain, RoundTip, SeededTip, clear_reconciled_uncertain,
    fetch_and_list_round, reconcile_uncertain_push, recover_pending_rekey_under_transport,
    verify_binding_unchanged,
};
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult, Link, MergeProgress, SyncDirection};
use crate::synchronise::{ROUNDS, Rebuild, pause};

#[derive(Debug)]
pub struct BoardExchangeOutcome<S> {
    pub publication: BoardPublication,
    pub tip: Oid,
    pub pulled: i64,
    pub pushed: i64,
    pub attempts: u32,
    pub progress: MergeProgress,
    pub forks: Vec<String>,
    pub repacked: bool,
    pub rebuilt: Option<String>,
    pub binding: BoardBinding,
    pub warnings: Vec<String>,
    pub state: S,
}

#[derive(Debug)]
pub struct BoardExchangeFailure {
    pub error: Error,
    pub publication: BoardPublication,
    pub pulled: i64,
    pub progress: MergeProgress,
    pub forks: Vec<String>,
    pub rebuilt: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub(super) struct ExchangeAccum {
    pub(super) merge: BoardMergeAcc,
    pub(super) warnings: Vec<String>,
}

impl ExchangeAccum {
    pub(super) fn fail(
        self,
        error: Error,
        publication: BoardPublication,
        rebuilt: Option<String>,
    ) -> Box<BoardExchangeFailure> {
        Box::new(BoardExchangeFailure {
            error,
            publication,
            pulled: self.merge.pulled,
            progress: self.merge.progress,
            forks: self.merge.forks,
            rebuilt,
            warnings: self.warnings,
        })
    }
}

pub(super) struct ReadyPush {
    pub(super) fetched_tip: Oid,
    pub(super) commit_oid: Oid,
    pub(super) commit_published: PublishedState,
    pub(super) new_uncertain: UncertainPush,
    pub(super) prior_in_flight: Option<UncertainPush>,
    pub(super) pushed: i64,
}

enum Step2Plan {
    NothingToPublish { tip: Oid },
    InterruptedConfirmed(Error),
    RefreshSeed,
    ReadyToPush(Box<ReadyPush>),
}

struct PrepareRound<'a> {
    store: &'a BoardStore,
    binding: &'a BoardBinding,
    seeded: Option<SeededTip>,
    effective_deadline: Deadline,
}

pub(super) enum RoundControl<S> {
    Done(Box<BoardExchangeOutcome<S>>),
    NextAttempt,
    RebuildAndRetry,
}

fn exchange_conflict_error(link: &Link<'_>) -> Error {
    let detail = if link.last_error.contains("[remote rejected]") {
        format!(" (the remote last answered: {})", link.last_error)
    } else {
        String::new()
    };
    Error::SyncConflict(format!(
        "the remote board kept moving; run `bead board sync` again{detail}"
    ))
}

pub fn exchange_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    mut seeded: Option<SeededTip>,
    lock_deadline: Deadline,
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    let mut acc = ExchangeAccum::default();
    let git_env = &store.workspace().settings.git;
    let effective_deadline = lock_deadline.min(git_env.deadline());
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let transport_lock = match store.lock_transport(effective_deadline, cancel) {
        Ok(lock) => lock,
        Err(err) => return Err(acc.fail(err.into(), BoardPublication::Unconfirmed, None)),
    };
    if let Err(err) =
        recover_pending_rekey_under_transport(store, &transport_lock, effective_deadline, cancel)
    {
        return Err(acc.fail(err, BoardPublication::Unconfirmed, None));
    }
    let binding = transport_lock.binding().clone();
    let mut link = match Link::new_board(&transport_lock, SyncDirection::Exchange) {
        Ok(link) => link,
        Err(err) => return Err(acc.fail(err, BoardPublication::Unconfirmed, None)),
    };
    let mut rebuild = Rebuild::Available;
    let mut attempt: u32 = 1;
    let initial_remote_tip = link.remote_ref_tip().ok().flatten();

    loop {
        if attempt > ROUNDS {
            return Err(acc.fail(
                exchange_conflict_error(&link),
                BoardPublication::Unconfirmed,
                link.rebuilt.clone(),
            ));
        }
        let round_seed = seeded.take().filter(|seed| seed.matches(&binding));
        let mut round_state: Option<V::State> = None;
        let step2 = match prepare_round(
            PrepareRound {
                store,
                binding: &binding,
                seeded: round_seed,
                effective_deadline,
            },
            &mut link,
            validator,
            &mut acc,
            &mut round_state,
        ) {
            Ok(plan) => plan,
            Err(error) if rebuild.consume_for_damage(&error) => {
                drop(round_state);
                if let Err(err) = link.rebuild() {
                    return Err(acc.fail(err, BoardPublication::Unconfirmed, link.rebuilt.clone()));
                }
                continue;
            }
            Err(error) => {
                drop(round_state);
                return Err(acc.fail(error, BoardPublication::Unconfirmed, link.rebuilt.clone()));
            }
        };
        let ready = match step2 {
            Step2Plan::NothingToPublish { tip } => {
                let tip_change = if initial_remote_tip.as_ref() == Some(&tip) {
                    TipChange::Same
                } else {
                    TipChange::Advanced
                };
                return finish_unchanged(
                    tip,
                    attempt,
                    binding,
                    round_state,
                    &mut link,
                    acc,
                    tip_change,
                );
            }
            Step2Plan::InterruptedConfirmed(err) => {
                drop(round_state);
                return Err(acc.fail(err, BoardPublication::Confirmed, link.rebuilt.clone()));
            }
            Step2Plan::RefreshSeed => {
                drop(round_state);
                continue;
            }
            Step2Plan::ReadyToPush(ready) => ready,
        };
        match execute_and_acknowledge(
            AckCtx {
                store,
                binding: &binding,
                ready: &ready,
                attempt,
            },
            &mut link,
            &mut rebuild,
            round_state,
            &mut acc,
        )? {
            RoundControl::Done(outcome) => return Ok(*outcome),
            RoundControl::NextAttempt => attempt += 1,
            RoundControl::RebuildAndRetry => {}
        }
    }
}

fn record_cleanup_failure(acc: &mut ExchangeAccum, result: Result<(), Error>, context: &str) {
    if let Err(err) = result {
        acc.warnings.push(format!(
            "failed to update uncertain-push.json after {context}: {err}"
        ));
    }
}

fn execute_and_acknowledge<S>(
    ctx: AckCtx<'_>,
    link: &mut Link<'_>,
    rebuild: &mut Rebuild,
    round_state: Option<S>,
    acc: &mut ExchangeAccum,
) -> Result<RoundControl<S>, Box<BoardExchangeFailure>> {
    let AckCtx {
        store,
        binding,
        ready,
        attempt,
    } = ctx;
    // Step 3 (outside ws.lock, still under transport.lock): unlocked push with tip lease.
    let push_result = link.push_board_commit(&ready.commit_oid, Some(&ready.fetched_tip));

    // Step 4: acknowledge using a dedicated uncancelled ws.lock cleanup budget.
    match push_result {
        BoardPushResult::Ok => finish_push_ok(
            AckCtx {
                store,
                binding,
                ready,
                attempt,
            },
            link,
            round_state,
            acc,
        ),
        BoardPushResult::Rejected => {
            // Restore any prior in-flight push marker: a transient `[remote rejected]` (e.g.
            // ref lock contention or unpacker error) does not prove the remote tip moved past it.
            let cleanup = clear_push_uncertain(
                store,
                binding,
                &ready.new_uncertain,
                ready.prior_in_flight.as_ref(),
            );
            record_cleanup_failure(acc, cleanup, "rejected push");
            drop(round_state);
            if let Err(err) = link.env().check() {
                return Err(std::mem::take(acc).fail(
                    err.into(),
                    BoardPublication::Unconfirmed,
                    link.rebuilt.clone(),
                ));
            }
            if let Err(err) = pause(attempt, &store.workspace().settings) {
                return Err(std::mem::take(acc).fail(
                    err,
                    BoardPublication::Unconfirmed,
                    link.rebuilt.clone(),
                ));
            }
            Ok(RoundControl::NextAttempt)
        }
        BoardPushResult::Refused { message } => {
            let cleanup = clear_push_uncertain(
                store,
                binding,
                &ready.new_uncertain,
                ready.prior_in_flight.as_ref(),
            );
            record_cleanup_failure(acc, cleanup, "refused push");
            drop(round_state);
            let error = Error::RemoteRefused(format!(
                "the remote refuses bead's update of {}; nothing was lost, and retrying will not \
                 help until the remote allows it: {message}",
                binding.ref_name
            ));
            Err(std::mem::take(acc).fail(
                error,
                BoardPublication::Unconfirmed,
                link.rebuilt.clone(),
            ))
        }
        BoardPushResult::Uncertain { message, error } => {
            drop(round_state);
            let err = error.unwrap_or_else(|| {
                Error::RemoteUnreachable(format!(
                    "the push did not complete; nothing was lost, run `bead board sync` again \
                     once the cause is fixed: {message}"
                ))
            });
            Err(std::mem::take(acc).fail(err, BoardPublication::Unknown, link.rebuilt.clone()))
        }
        BoardPushResult::FailedBeforeStart(error) => {
            let cleanup = clear_push_uncertain(
                store,
                binding,
                &ready.new_uncertain,
                ready.prior_in_flight.as_ref(),
            );
            record_cleanup_failure(acc, cleanup, "failed push pre-start");
            drop(round_state);
            if rebuild.consume_for_damage(&error) {
                if let Err(err) = link.rebuild() {
                    return Err(std::mem::take(acc).fail(
                        err,
                        BoardPublication::Unconfirmed,
                        link.rebuilt.clone(),
                    ));
                }
                return Ok(RoundControl::RebuildAndRetry);
            }
            Err(std::mem::take(acc).fail(
                error,
                BoardPublication::Unconfirmed,
                link.rebuilt.clone(),
            ))
        }
    }
}

fn prepare_round<V: BoardValidator>(
    ctx: PrepareRound<'_>,
    link: &mut Link<'_>,
    validator: &mut V,
    acc: &mut ExchangeAccum,
    state_out: &mut Option<V::State>,
) -> Result<Step2Plan, Error> {
    let PrepareRound {
        store,
        binding,
        seeded,
        effective_deadline,
    } = ctx;
    // Never reconcile an active uncertain-push.json against an unrefetched seed: force a fresh
    // fetch whenever any uncertain marker exists or cannot be read as absent.
    let usable_seed = match UncertainPush::read(store.dir()) {
        Ok(None) => seeded,
        Ok(Some(_)) | Err(_) => None,
    };
    let (round_tip, listing) = fetch_and_list_round(store, link, binding, usable_seed)?;
    let tip = round_tip.oid().clone();
    let reconciled = reconcile_uncertain_push(link, binding, &tip, store.dir())?;
    if matches!(reconciled, ReconciledUncertain::Stale) {
        return Err(Error::Store(beadroll_store::Error::Config(
            "board store has a stale or corrupt uncertain-push.json from a prior binding; run \
             `bead board rebind --force` to clear it"
                .to_owned(),
        )));
    }
    let prior_in_flight = match &reconciled {
        ReconciledUncertain::StillInFlight(up) => Some(up.clone()),
        _ => None,
    };
    let cancel = store
        .workspace()
        .settings
        .git
        .cancellation()
        .map(Arc::as_ref);

    let ws_ctx = PrepareWsCtx {
        store,
        binding,
        round_tip,
        listing,
        reconciled,
        prior_in_flight,
        effective_deadline,
        cancel,
    };
    let step2_result = prepare_under_ws_lock(ws_ctx, link, validator, acc, state_out);
    validator.after_unlock();
    step2_result
}

struct PrepareWsCtx<'a> {
    store: &'a BoardStore,
    binding: &'a BoardBinding,
    round_tip: RoundTip,
    listing: Vec<beadroll_git::TreeEntry>,
    reconciled: ReconciledUncertain,
    prior_in_flight: Option<UncertainPush>,
    effective_deadline: Deadline,
    cancel: Option<&'a beadroll_git::Cancel>,
}

fn prepare_under_ws_lock<V: BoardValidator>(
    ctx: PrepareWsCtx<'_>,
    link: &mut Link<'_>,
    validator: &mut V,
    acc: &mut ExchangeAccum,
    state_out: &mut Option<V::State>,
) -> Result<Step2Plan, Error> {
    let PrepareWsCtx {
        store,
        binding,
        round_tip,
        listing,
        reconciled,
        prior_in_flight,
        effective_deadline,
        cancel,
    } = ctx;
    let tip = round_tip.oid().clone();
    let ws_lock = store.lock_ws(effective_deadline, cancel)?;
    verify_binding_unchanged(ws_lock.binding(), binding)?;
    if matches!(round_tip, RoundTip::Seeded(_))
        && seed_contradicts_published_state(store.dir(), link, ws_lock.binding(), &listing)?
    {
        return Ok(Step2Plan::RefreshSeed);
    }
    if matches!(round_tip, RoundTip::Fetched(_)) {
        prune_contradicted_published_state(store.dir(), &ws_lock, ws_lock.binding(), &listing)?;
    }
    let merge = merge_board_segments(link, &tip, ws_lock.binding(), &listing, &mut acc.merge)?;
    if matches!(round_tip, RoundTip::Fetched(_)) {
        // Persist fetched publication digests BEFORE validation or push so a refused/failed push
        // after a remote backup rollback never leaves obsolete digests authorizing safe forget.
        let meta = BoardMeta {
            last_sync: Some(utc_now(&store.workspace().settings.clock)),
            published_state: Some(merge.published_state.clone()),
        };
        ws_lock.write_meta(&meta)?;
        if let Some(lock) = link.board_transport_lock() {
            let _ = lock.clear_publication_dirty();
        }
    }
    let built = link.build_board_tree(&tip)?;
    let validated =
        match validator.validate_after_merge(&ws_lock, SyncDirection::Exchange, acc.merge.progress)
        {
            Ok(state) => state,
            Err(err)
                if err.interrupted()
                    && matches!(round_tip, RoundTip::Fetched(_))
                    && matches!(built, BoardBuiltTree::Unchanged) =>
            {
                let _ = clear_reconciled_uncertain(store, &ws_lock, &reconciled);
                return Ok(Step2Plan::InterruptedConfirmed(err));
            }
            Err(err) => return Err(err),
        };
    *state_out = Some(validated);
    clear_reconciled_uncertain(store, &ws_lock, &reconciled)?;
    match built {
        BoardBuiltTree::Unchanged => {
            // A seeded no-op cannot prove the remote tip did not advance or get deleted since
            // PullOnly; force a fresh fetch before returning Confirmed.
            if matches!(round_tip, RoundTip::Seeded(_)) {
                return Ok(Step2Plan::RefreshSeed);
            }
            Ok(Step2Plan::NothingToPublish {
                tip: round_tip.into_oid(),
            })
        }
        BoardBuiltTree::Changed { tree, digests } => {
            let pushed = count_newly_pushed_lines(link, &digests, &merge.remote_lines)?;
            let commit_oid = link.build_board_commit(Some(&tip), &tree, "sync")?;
            let commit_published = build_published_state(ws_lock.binding(), digests);
            let new_uncertain = UncertainPush {
                binding_epoch: binding.binding_epoch,
                endpoint: binding.endpoint.clone(),
                fetched_tip: Some(tip.clone()),
                commit_oid: commit_oid.clone(),
                commit_published: commit_published.clone(),
            };
            ws_lock.write_uncertain_push(&new_uncertain)?;
            Ok(Step2Plan::ReadyToPush(Box::new(ReadyPush {
                fetched_tip: tip,
                commit_oid,
                commit_published,
                new_uncertain,
                prior_in_flight,
                pushed,
            })))
        }
    }
}
