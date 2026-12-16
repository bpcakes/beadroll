use crate::id::EventId;
use crate::journal::Rest;
use crate::op::{Ending, Op};
use crate::state::Knowledge;

// Only an immediate takeover and release in the same attempt hands back
// the original holder's work. Separate commands start a new work history.
pub(super) fn pair<'a>(
    k: &Knowledge,
    at: usize,
    release: &Rest,
    ending: &Ending,
    what: impl Fn(usize) -> Option<&'a Rest>,
) -> Option<(EventId, EventId)> {
    let claim = ending.claim.as_ref()?.id()?;
    let (_, current) = k.events.get_index(at)?;
    let (index, _, previous) = k.events.get_full(&claim)?;
    let takeover = what(index)?;
    if !release.follows_in_attempt(takeover)
        || current.deps() != [claim]
        || current.actor() != previous.actor()
        || release.issue != takeover.issue
        || takeover.place.is_some()
    {
        return None;
    }
    let Op::Claim(claiming) = &takeover.op else {
        return None;
    };
    if claiming.provisional() || claiming.reason.is_none() || claiming.reason != ending.reason {
        return None;
    }
    Some((claim, claiming.takeover_of()?.id()?))
}
