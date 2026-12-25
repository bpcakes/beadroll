//! Stands in for a write that asks no remote, which leaves whatever is pending as it is.

use std::rc::Rc;

use super::super::protocol::Effects;
use super::effects::{Change, Simulated};
use super::world::{Request, Shared, Verb, Wording};
use crate::error::Error;

const COMMENTS: Request = Request {
    verb: Verb::Comment,
    wording: Wording::Otherwise,
};

pub(super) async fn write(shared: &Shared, actor: usize, id: usize) -> Result<(), Error> {
    let mut on = Simulated::new(Rc::clone(shared), actor, id, COMMENTS);
    let lock = on.lock().await?;
    if !on.has_journals() {
        return Err(on.nothing_published());
    }
    on.append(&lock, &mut Change::Comment).await?;
    let mut own = on.receipts();
    if !own.is_empty() && shared.borrow_mut().fault("unread-receipt", 4) {
        let which = shared.borrow_mut().tape.below(own.len());
        own.remove(which);
    }
    on.retire(&lock, own).await
}
