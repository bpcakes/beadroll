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

use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_store::{Workspace, ensure_replica_id, read, receipt_files, view_outline};
use beadroll_sync::{NetworkMode, Tx, coordinated};

use super::list::{ReadyArgs, ready_in};
use super::ownership::{ClaimStep, claim_note, command_signature, details, still_held};
use super::show::lines_of;
use super::{
    Context, Failure, Line, Outcome, OwnershipArgs, issue_line, listed, need_tracker, view_of,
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
    /// answer, and `coordinated` recognised it by its receipt instead of claiming again.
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
    let earlier = signed_before(ctx.ws, &signature);
    let mut choice = Choice::Unasked;
    let mut lost = Vec::new();
    // Online only: an offline one was refused above.
    let mode = coordinated(
        ctx.ws,
        ctx.actor,
        NetworkMode::Online,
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
    let key = match choice {
        Choice::Issue(_, key) => key,
        Choice::Nothing(nothing) => {
            let st = view_outline(ctx.ws)?;
            let (result, lines) = listed(&st, &[], &nothing);
            return Ok(Outcome::new(result, lines).answered_from(st));
        }
        Choice::Unasked => accepted_earlier(ctx, &earlier)?,
    };
    let keys = [OsString::from(key)];
    let st = view_of(ctx.ws, &keys)?;
    still_held(ctx, &st, &keys)?;
    let result = details(&st, &keys)?;
    // No note of what blocks the issue, as `claim ID` adds for one it claims though something
    // blocks it (`ownership::blocked_notes`): an issue is ready only when nothing does
    // (`State::is_ready`), so this command never claims such a one, and the issue printed in full
    // below names its dependencies whatever has become of them since.
    let mut lines: Vec<Line> = Vec::new();
    for item in &result {
        lines.push(format!("{} ({})", issue_line("Claimed", item), claim_note(mode)).into());
        lines.extend(lines_of(item));
    }
    Ok(Outcome::new(Value::from(result), lines).answered_from(st))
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

/// The claims that earlier runs of this command line left a receipt for: a receipt is named after
/// its attempt's first event, which for a claim alone is the claim.
fn signed_before(ws: &Workspace, signature: &str) -> Vec<EventId> {
    receipt_files(ws)
        .into_iter()
        .filter(|path| read(path).is_ok_and(|signed| signed == signature.as_bytes()))
        .filter_map(|path| EventId::parse(path.file_stem()?.to_str()?))
        .collect()
}

/// The key of the issue an earlier run of this command line claimed, which the remote accepted
/// before that run could answer: the one this actor still holds by one of the claims `earlier`
/// names. When it holds none of them any more, that issue has changed hands or its claim has
/// ended, and the receipt that answered for it is retired, so the next run chooses afresh.
fn accepted_earlier(ctx: &Context<'_>, earlier: &[EventId]) -> Result<String, Failure> {
    let st = view_outline(ctx.ws)?;
    let replica = ensure_replica_id(&ctx.ws.settings)?;
    let me = ctx.actor.label(&replica);
    let held = st.issues().filter_map(|issue| {
        let held = issue.claim()?;
        (me.is(&held.owner) && earlier.contains(&held.id)).then_some((held.id, issue.key()))
    });
    match held.max_by_key(|(claim, _)| *claim) {
        Some((_, key)) => Ok(key.to_owned()),
        None => Err(Failure::new(
            Code::AlreadyClaimed,
            "an earlier claim --next of yours was accepted, but the issue it took has since \
             changed hands or its claim has ended; run it again to take the next",
        )),
    }
}
