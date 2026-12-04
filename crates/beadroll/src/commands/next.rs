//! `bead claim --next [ID]`: takes the first issue `bead ready [ID]` would list, and answers with
//! it in full, as `bead show` prints it.
//!
//! The issue is chosen inside the claim's own transaction (`beadroll_sync::coordinated`), each of
//! whose rounds decides on the state its fetch has just merged. So an issue someone claimed since
//! this machine last synced is not ready where the choice is made and is never gone for, and the
//! common case costs what `bead claim ID` costs: one fetch and one push. A sync first would add a
//! fetch to every run; choosing on this machine's view and claiming that would lose a whole round
//! to `ALREADY_CLAIMED` exactly when the view is old.
//!
//! When another owner's claim of the chosen issue reaches the remote between that fetch and the
//! push, the remote rejects the push, and the next round, on the state that brought their claim
//! back, chooses again: the issue after it. [`NEXT_ATTEMPTS`] bounds how many issues are gone for
//! this way. Every other failure stops the command as it stops `bead claim ID`, and nothing is
//! ever claimed provisionally: `--offline` is refused.
//!
//! A repeat of the command line would choose again rather than find its claim made, so the receipt
//! of the claim the remote accepted stays until the answer is written
//! ([`beadroll_sync::coordinated_until_answered`], [`Delivered`]): a run stopped before then, after
//! its push or after its claim counts here, is answered for by the next run, which recognises the
//! receipt under the store lock and answers with the issue that claim is of.

use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_store::view_outline;
use beadroll_sync::{Accepted, NetworkMode, Tx, coordinated_until_answered};

use super::list::{ReadyArgs, ready_in};
use super::ownership::{ClaimStep, claim_note, command_signature, details_of, still_holds};
use super::show::lines_of;
use super::{
    Context, Delivered, Failure, Line, Outcome, OwnershipArgs, issue_line, listed, need_tracker,
    texts_in,
};

/// How many ready issues one `claim --next` goes for: each after the first because another owner's
/// claim of the one before it reached the remote between this command's fetch and its push. Having
/// lost that many it stops and says so, rather than chase a queue that others are emptying: every
/// one costs a fetch, a push and the wait between rounds, and all of them together stay within
/// the rounds any coordinated command has ([`beadroll_sync::ROUNDS`]).
pub(crate) const NEXT_ATTEMPTS: usize = 5;

/// What the transaction chose, the last time a round asked it to.
enum Choice {
    /// No round asked: an earlier run of this command line had been accepted before it could
    /// answer, and the transaction recognised it by its receipt instead of claiming again.
    Unasked,
    /// Nothing was ready: the line `ready` says so with, and why, of the state that was judged.
    Nothing(String),
    /// This issue, by its id and its key.
    Issue(EventId, String),
}

/// `bead claim --next [ID]`: claims the first ready issue, beneath `ID` when one is given, and
/// answers with the claim's line and the issue as `show` prints it; `--json` with the array `claim`
/// answers with, holding that issue. With nothing ready it claims nothing and says so, an empty
/// array in `--json`.
pub(crate) fn claim_next(ctx: &Context<'_>, args: &OwnershipArgs) -> Result<Outcome, Failure> {
    let root = match args.ids.as_slice() {
        [] => None,
        [root] => Some(root.clone()),
        // the parser refuses these before any command runs
        _ => {
            return Err(Failure::new(
                Code::Usage,
                "claim --next takes one ID at most: the issue whose subtree it takes from",
            ));
        }
    };
    if args.network == NetworkMode::Offline {
        return Err(Failure::new(
            Code::Validation,
            "claim --next takes what the remote says is free, so it cannot be --offline; to claim \
             provisionally, name the issue: bead claim ID --offline",
        ));
    }
    let scope = ReadyArgs::beneath(root);
    let signature = command_signature(ctx.actor, &args.asked, None);
    let mut choice = Choice::Unasked;
    let mut lost = Vec::new();
    // Online only: an offline one was refused above.
    let done = coordinated_until_answered(
        ctx.ws,
        ctx.actor,
        args.remote.as_deref(),
        &signature,
        |tx, mode| match choose(ctx, tx, &scope, &mut choice, &mut lost)? {
            Some(key) => {
                let step = ClaimStep {
                    actor: ctx.actor,
                    keys: std::slice::from_ref(&key),
                    takeover: None,
                };
                step.run(tx, mode)
            }
            None => Ok(mode),
        },
    )?;
    if let Choice::Nothing(nothing) = choice {
        let st = view_outline(ctx.ws)?;
        let (result, lines) = listed(&st, &[], &nothing);
        return Ok(Outcome::new(result, lines).answered_from(st));
    }
    // The issue is the one the claim the remote accepted is of, whether this run's or an earlier
    // run's it recognised; on a tracker with no remote, the one chosen. By its id, not its key,
    // which a merge since the choice may have given another issue.
    let chosen = match choice {
        Choice::Issue(uid, _) => Some(uid),
        Choice::Nothing(_) | Choice::Unasked => None,
    };
    let uid = (done.accepted.as_ref().and_then(claimed_in))
        .or(chosen)
        .ok_or_else(|| {
            Failure::new(
                Code::Unresolved,
                "claim --next went through, but which issue it claimed cannot be read here; \
                 bead claims lists what you hold",
            )
        })?;
    let st = texts_in(ctx.ws, view_outline(ctx.ws)?, [uid])?;
    let issue = st.issue(uid).ok_or_else(|| {
        Failure::new(
            Code::IssueNotFound,
            format!("{uid}: the issue claim --next claimed is not in this store"),
        )
    })?;
    if let Err(gone) = still_holds(ctx, issue) {
        // that is the answer: the claim changed hands or ended, and the receipt that answered for
        // it goes with it, so that the next run chooses afresh
        if let Some(accepted) = done.accepted {
            accepted.retire()?;
        }
        return Err(gone);
    }
    let result = details_of(&st, &[issue])?;
    // No note of what blocks the issue, as `claim ID` adds for one it claims though something
    // blocks it (`ownership::blocked_notes`): an issue is ready only when nothing does
    // (`State::is_ready`), so this command never claims such a one, and the issue printed in full
    // below names its dependencies whatever has become of them since.
    let note = claim_note(done.mode);
    let mut lines: Vec<Line> = Vec::new();
    for item in &result {
        lines.push(format!("{} ({note})", issue_line("Claimed", item)).into());
        lines.extend(lines_of(item));
    }
    let retire = (done.accepted).map(|accepted| Delivered::new(move || Ok(accepted.retire()?)));
    let outcome = Outcome::new(Value::from(result), lines).answered_from(st);
    Ok(outcome.once_delivered(retire))
}

/// A round's choice, made on the state the round decides on: the key of the first ready issue in
/// `scope`, or `None` when nothing is ready, with what `ready` says then of that same state (how
/// many issues in the scope are blocked and how many held). The issue the round before chose counts as lost when
/// this state shows it held by someone else, and the round fails with `ALREADY_CLAIMED`, naming
/// them, once [`NEXT_ATTEMPTS`] are.
fn choose(
    ctx: &Context<'_>,
    tx: &mut Tx<'_>,
    scope: &ReadyArgs,
    choice: &mut Choice,
    lost: &mut Vec<String>,
) -> Result<Option<OsString>, Failure> {
    let me = ctx.actor.label(tx.replica());
    let st = tx.state()?;
    need_tracker(st)?;
    if let Choice::Issue(uid, key) = &*choice
        && (st.issue(*uid).and_then(Issue::claim)).is_some_and(|held| !me.is(&held.owner))
    {
        lost.push(key.clone());
    }
    if lost.len() >= NEXT_ATTEMPTS {
        return Err(Failure::new(
            Code::AlreadyClaimed,
            format!(
                "claim --next stopped after {NEXT_ATTEMPTS} attempts: each issue it went for was \
                 claimed by someone else first ({}); run it again",
                lost.join(", ")
            ),
        ));
    }
    let ready = ready_in(st, scope)?;
    *choice = match ready.items.first() {
        Some(issue) => Choice::Issue(issue.uid(), issue.key().to_owned()),
        None => Choice::Nothing(ready.otherwise.line(ctx.output)?),
    };
    Ok(match choice {
        Choice::Issue(_, key) => Some(OsString::from(key.as_str())),
        Choice::Nothing(_) | Choice::Unasked => None,
    })
}

/// The issue the claim `accepted` holds is of: the one its first event, the claim, names. `None`
/// when its attempt file cannot be read.
fn claimed_in(accepted: &Accepted) -> Option<EventId> {
    let events = accepted.events();
    EventId::parse(events.first()?.get("issue")?.as_str()?)
}
