use beadroll_store::{Actor, Workspace};
use beadroll_sync::{Error, Mode};
use beadroll_test_support::{Gate, PublishedPair, alongside};

use crate::support::{actor, lost_acknowledgement};

mod fences_and_confirmation;
mod retried_release;
mod unpublished_claims;

fn during_lost_reply<T: Send>(
    pair: &PublishedPair,
    command: impl FnOnce(&Workspace, &Actor, &str) -> Result<Mode, Error>,
    edit: impl FnOnce() -> T + Send,
) -> (Result<Mode, Error>, T) {
    let gate = Gate::new(&pair.sandbox, "backoff");
    let ws = lost_acknowledgement(&pair.sandbox, &pair.a, &gate);
    let actor = actor(&pair.a);
    let (result, written) = alongside(
        || command(&ws, &actor, &pair.key),
        |done| gate.meet(done, edit),
    );
    assert_eq!(ws.settings.failpoints.hits("push.reply"), 1);
    (
        result,
        written.expect("a round followed the lost acknowledgement"),
    )
}
