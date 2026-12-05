use std::cell::RefCell;

use super::State;
use crate::json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyClaim {
    Free,
    Claimed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ask {
    pub(crate) key: String,
    pub(crate) claimed: bool,
    pub(crate) awaited: bool,
    pub(crate) mid_batch: bool,
}

thread_local! {
    static ASKED: RefCell<Vec<Ask>> = const { RefCell::new(Vec::new()) };
}

fn holds(state: &State, key: &str) -> bool {
    state.by_key.contains_key(key)
        || (state.issues.values()).any(|issue| {
            (issue.dangling.iter())
                .any(|dep| dep.get("depends_on_id").and_then(Value::as_str) == Some(key))
        })
}

pub(super) fn agrees(state: &State, key: &str, claim: KeyClaim) {
    let claimed = claim == KeyClaim::Claimed;
    assert_eq!(
        claimed,
        holds(state, key),
        "whether {key:?} is claimed, asked of the key and of every key collected"
    );
    let mid_batch = (state.issues.values())
        .any(|issue| (issue.dangling.iter()).any(|dep| matches!(dep, Value::Null)));
    let ask = Ask {
        key: key.to_owned(),
        claimed,
        awaited: claimed && !state.by_key.contains_key(key),
        mid_batch,
    };
    ASKED.with(|asked| asked.borrow_mut().push(ask));
}

pub(crate) fn taken() -> Vec<Ask> {
    ASKED.with(|asked| std::mem::take(&mut *asked.borrow_mut()))
}
