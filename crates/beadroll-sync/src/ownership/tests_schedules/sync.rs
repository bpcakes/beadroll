//! Stands in for `bead sync`, whose order is not a protocol yet.

use std::rc::Rc;

use beadroll_git::PushOutcome;

use super::super::protocol::Effects;
use super::effects::Simulated;
use super::world::{Request, Shared, Verb, Wording};
use crate::error::Error;
use crate::link::PublishMode;
use crate::synchronise::{ROUNDS, Rebuild};

const ASKS_NOTHING: Request = Request {
    verb: Verb::Comment,
    wording: Wording::ByName,
};

pub(super) async fn sync(shared: &Shared, actor: usize, id: usize) -> Result<(), Error> {
    let mut on = Simulated::new(Rc::clone(shared), actor, id, ASKS_NOTHING);
    let mut rebuild = Rebuild::Available;
    for _ in 1..=ROUNDS {
        match round(&mut on).await {
            Ok(PushOutcome::Ok) => return Ok(()),
            Ok(PushOutcome::Rejected) => {}
            Ok(PushOutcome::Refused) => return Err(on.refused()),
            Ok(PushOutcome::Uncertain) => return Err(on.unresolved()),
            Err(error) if rebuild.consume_for_damage(&error) => {
                let lock = on.lock().await?;
                on.rebuild(&lock).await?;
            }
            Err(error) => return Err(error),
        }
    }
    Err(on.contended())
}

async fn round(on: &mut Simulated) -> Result<PushOutcome, Error> {
    let mut tip = on.fetch_tip().await?;
    let lock = on.lock().await?;
    if !on.sweep(&lock).await?.is_empty() {
        tip = on.fetch_tip().await?;
    }
    let merged = on.merge_tip(tip).await?;
    on.drop_accepted_pending(&lock, &merged).await?;
    if tip.is_none() && !on.has_journals() {
        return Err(on.nothing_published());
    }
    let swept = on.sweep(&lock).await?;
    let mode = match swept.is_empty() {
        true => PublishMode::IfChanged,
        false => PublishMode::Fence,
    };
    let outcome = on.push(None, mode).await?;
    if outcome == PushOutcome::Ok {
        on.drop_swept(&lock, swept).await?;
        on.note_published(&lock).await;
    }
    Ok(outcome)
}
