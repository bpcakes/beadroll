use super::{BoardCaller, ThreadContext, ThreadCursor, classify_standalone_await_tag};
use crate::board::ancestry::PlacedKind;
use crate::board::awaiting::{AwaitOpKind, AwaitOpRecord};
use crate::board::state::{BoardProjection, BoardThread};
use crate::id::EventId;

fn asks_for(op: &AwaitOpRecord, handle: &str) -> bool {
    matches!(&op.kind, AwaitOpKind::ThreadAwait { await_add, .. }
        if await_add.iter().any(|h| h == handle))
}

pub(super) fn should_defer(
    thread: &BoardThread,
    op: &AwaitOpRecord,
    caller: &BoardCaller,
    ctx: ThreadContext,
) -> bool {
    classify_standalone_await_tag(thread, op, caller, ctx).is_some()
        || (!caller.owns(&op.actor) && asks_for(op, caller.handle()))
}

pub(super) fn inactive_asks<'a>(
    thread: &'a BoardThread,
    handle: &'a str,
) -> impl Iterator<Item = &'a AwaitOpRecord> + 'a {
    let live = thread.awaiting.explicit.get(handle);
    thread.await_ops.iter().filter(move |op| {
        asks_for(op, handle) && !live.is_some_and(|tags| tags.contains_key(&op.event_id))
    })
}

pub(super) fn compact_unknowns(
    tc: &mut ThreadCursor,
    projection: &BoardProjection,
    thread_uid: EventId,
    caller: &BoardCaller,
    limit: usize,
) -> bool {
    let handle = caller.handle();
    let ancestry = projection.ancestry();
    let thread = projection.thread(thread_uid);
    if !tc.deferred_unknown.is_empty()
        && let Some(thread) = thread
    {
        // Only standalone clears, replacements and closes survive every message retraction.
        let cleared = ancestry.strict_past_clock(thread.await_ops.iter().filter_map(|op| {
            let clears = match &op.kind {
                AwaitOpKind::ThreadClose => true,
                AwaitOpKind::ThreadAwait {
                    await_clear,
                    await_replace,
                    ..
                } => {
                    await_clear.is_clear()
                        || await_replace
                            .as_ref()
                            .is_some_and(|keep| !keep.iter().any(|h| h == handle))
                }
                _ => false,
            };
            clears.then_some(op.event_id)
        }));
        for op in inactive_asks(thread, handle) {
            let id = op.event_id;
            if !thread.kind_heads.contains_key(&id)
                && ancestry
                    .get(id)
                    .is_some_and(|node| cleared.reaches_node(ancestry, node))
            {
                tc.deferred_unknown.remove(&id);
            }
        }
    }

    if tc.unknown_overflow_digest.is_none() && tc.deferred_unknown.len() <= limit {
        return false;
    }
    if let Some(thread) = thread {
        let ctx = ThreadContext::for_thread(projection, thread, caller, None);
        for op in inactive_asks(thread, handle) {
            if classify_standalone_await_tag(thread, op, caller, ctx).is_none() {
                tc.deferred_unknown.remove(&op.event_id);
            }
        }
    }
    tc.deferred_unknown.retain(|&id| {
        ancestry
            .get(id)
            .is_some_and(|node| !matches!(node.kind, PlacedKind::Flaw { .. }))
    });
    true
}
