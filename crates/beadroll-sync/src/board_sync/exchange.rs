use beadroll_git::{Cancel, Deadline, Oid};
use beadroll_store::{BoardBinding, BoardMeta, BoardStore, PublishedState, UncertainPush};

use super::BoardValidator;
use super::ack::{
    AckCtx, build_published_state, clear_push_uncertain, finish_push_ok, finish_unchanged,
};
use super::merge::{count_newly_pushed_lines, merge_board_segments};
use super::probe::utc_now;
use super::pull::{
    BoardPublication, ReconciledUncertain, SeededTip, clear_matching_uncertain,
    reconcile_uncertain_push, verify_binding_unchanged,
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
}

#[derive(Default)]
pub(super) struct ExchangeAccum {
    pub(super) pulled: i64,
    pub(super) progress: MergeProgress,
    pub(super) forks: Vec<String>,
}

impl ExchangeAccum {
    fn absorb(&mut self, pulled: i64, progress: MergeProgress, forks: Vec<String>) {
        self.pulled += pulled;
        self.progress = self.progress.merge(progress);
        self.forks.extend(forks);
    }

    pub(super) fn fail(
        self,
        error: Error,
        publication: BoardPublication,
        rebuilt: Option<String>,
    ) -> Box<BoardExchangeFailure> {
        Box::new(BoardExchangeFailure {
            error,
            publication,
            pulled: self.pulled,
            progress: self.progress,
            forks: self.forks,
            rebuilt,
        })
    }
}

pub(super) struct ReadyPush {
    pub(super) fetched_tip: Oid,
    pub(super) commit_oid: Oid,
    pub(super) commit_published: PublishedState,
    pub(super) new_uncertain: UncertainPush,
    pub(super) prior_in_flight: Option<UncertainPush>,
    pub(super) pulled: i64,
    pub(super) pushed: i64,
    pub(super) progress: MergeProgress,
    pub(super) forks: Vec<String>,
}

enum Step2Plan {
    NothingToPublish {
        tip: Oid,
        pulled: i64,
        progress: MergeProgress,
        forks: Vec<String>,
    },
    ReadyToPush(Box<ReadyPush>),
}

struct PrepareRound<'a> {
    store: &'a BoardStore,
    binding: &'a BoardBinding,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
    cancel: Option<&'a Cancel>,
}

pub(super) enum RoundControl<S> {
    Done(Box<BoardExchangeOutcome<S>>),
    NextAttempt,
    RebuildAndRetry,
}

pub fn exchange_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    mut seeded: Option<SeededTip>,
    lock_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    let mut acc = ExchangeAccum::default();
    let transport_lock = match store.lock_transport(lock_deadline, cancel) {
        Ok(lock) => lock,
        Err(err) => return Err(acc.fail(err.into(), BoardPublication::Unconfirmed, None)),
    };
    let binding = transport_lock.binding().clone();
    let mut link = match Link::new_board(&transport_lock, SyncDirection::Exchange) {
        Ok(link) => link,
        Err(err) => return Err(acc.fail(err, BoardPublication::Unconfirmed, None)),
    };
    let mut rebuild = Rebuild::Available;
    let mut attempt: u32 = 1;

    loop {
        if attempt > ROUNDS {
            let detail = if link.last_error.contains("[remote rejected]") {
                format!(" (the remote last answered: {})", link.last_error)
            } else {
                String::new()
            };
            let error = Error::SyncConflict(format!(
                "the remote board kept moving; run `bead board sync` again{detail}"
            ));
            return Err(acc.fail(error, BoardPublication::Unconfirmed, link.rebuilt.clone()));
        }
        let round_seed = seeded.take().filter(|seed| seed.matches(&binding));
        let mut round_state: Option<V::State> = None;
        let step2 = match prepare_round(
            PrepareRound {
                store,
                binding: &binding,
                seeded: round_seed,
                lock_deadline,
                cancel,
            },
            &mut link,
            validator,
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
        let mut ready = match step2 {
            Step2Plan::NothingToPublish {
                tip,
                pulled,
                progress,
                forks,
            } => {
                acc.absorb(pulled, progress, forks);
                return finish_unchanged(tip, attempt, binding, round_state, &link, acc);
            }
            Step2Plan::ReadyToPush(ready) => ready,
        };
        acc.absorb(
            ready.pulled,
            ready.progress,
            std::mem::take(&mut ready.forks),
        );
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
            let _ = clear_push_uncertain(store, binding, &ready.new_uncertain, None);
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
            let _ = clear_push_uncertain(
                store,
                binding,
                &ready.new_uncertain,
                ready.prior_in_flight.as_ref(),
            );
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
            // Retain uncertain-push.json on disk for 3-way reconciliation on next sync/pull.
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
            let _ = clear_push_uncertain(
                store,
                binding,
                &ready.new_uncertain,
                ready.prior_in_flight.as_ref(),
            );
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
    state_out: &mut Option<V::State>,
) -> Result<Step2Plan, Error> {
    let PrepareRound {
        store,
        binding,
        seeded,
        lock_deadline,
        cancel,
    } = ctx;
    let tip = fetch_or_use_seeded(link, binding, seeded)?;
    let listing = link.listing(&tip)?;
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

    // Step 2 (under ws.lock): merge, validate, build commit, pre-write uncertain-push.json.
    let ws_lock = store.lock_ws(lock_deadline, cancel)?;
    verify_binding_unchanged(ws_lock.binding(), binding)?;
    let merge = merge_board_segments(link, &tip, ws_lock.binding(), &listing)?;
    *state_out =
        Some(validator.validate_after_merge(&ws_lock, SyncDirection::Exchange, merge.progress)?);
    match &reconciled {
        ReconciledUncertain::AcceptedClear(up) | ReconciledUncertain::DisplacedClear(up) => {
            clear_matching_uncertain(store, &ws_lock, up)?;
        }
        ReconciledUncertain::None
        | ReconciledUncertain::StillInFlight(_)
        | ReconciledUncertain::Stale => {}
    }
    match link.build_board_tree(&tip)? {
        BoardBuiltTree::Unchanged => {
            let meta = BoardMeta {
                last_sync: Some(utc_now(&store.workspace().settings.clock)),
                published_state: Some(merge.published_state),
            };
            ws_lock.write_meta(&meta)?;
            Ok(Step2Plan::NothingToPublish {
                tip,
                pulled: merge.pulled,
                progress: merge.progress,
                forks: merge.forks,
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
                pulled: merge.pulled,
                pushed,
                progress: merge.progress,
                forks: merge.forks,
            })))
        }
    }
}

fn fetch_or_use_seeded(
    link: &mut Link<'_>,
    binding: &BoardBinding,
    seeded: Option<SeededTip>,
) -> Result<Oid, Error> {
    if let Some(seed) = seeded {
        link.prepare_board_repository()?;
        if link.has_commit(&seed.tip)? {
            match link.check_board_manifest(&seed.tip) {
                Ok(()) => return Ok(seed.tip),
                Err(err @ Error::SyncRepoDamaged(_)) => return Err(err),
                Err(_) => {}
            }
        }
    }
    let Some(tip) = link.fetch()? else {
        return Err(Error::ManifestMissing(format!(
            "bound board ref {} is missing on {}",
            binding.ref_name,
            link.url_text()
        )));
    };
    Ok(tip)
}
