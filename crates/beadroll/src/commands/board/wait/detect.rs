mod advance;
mod diff;
mod invalidation;
mod seed;

use beadroll_core::board::{
    AwaitAnswerKind, BoardCaller, BoardProjection, BoardThread, Digest128, InboxPriority,
    ThreadStatus, ValidatedCoverage,
};
use beadroll_core::id::EventId;
use beadroll_git::Env;

pub(super) use advance::{
    apply_owned_active_sync_in_memory, apply_owned_active_sync_monotonic, apply_silent_op_delivery,
    apply_watch_advance, apply_watch_advance_monotonic,
};
pub(super) use seed::{SeedBoardInput, seed_board_watch_state};

use super::cursor_codec::{
    AwaitStateSnapshot, BoardKey, BoardWatchState, WaitFilter, WatchedThreadState,
};
use crate::commands::Failure;
use crate::commands::board::StreamMode;

#[derive(Clone, Debug)]
pub(super) struct WatchEvent {
    pub(super) board_alias: String,
    pub(super) board_key: BoardKey,
    pub(super) thread_uid: EventId,
    pub(super) thread_id: String,
    pub(super) channel: String,
    pub(super) kind: String,
    pub(super) status: ThreadStatus,
    pub(super) root_retracted: bool,
    pub(super) awaiting: Vec<String>,
    pub(super) caller_actionable: bool,
    pub(super) caller_handoffs: Option<AwaitAnswerKind>,
    pub(super) payload: WatchEventPayload,
    pub(super) advance: WatchAdvance,
    pub(super) sort_priority: InboxPriority,
    pub(super) sort_event_id: EventId,
}

#[derive(Clone, Debug)]
pub(super) enum WatchEventPayload {
    Message {
        msg_uid: EventId,
        id: String,
        is_root: bool,
        author: String,
        agent: Option<String>,
        project: Option<String>,
        at_ms: u64,
        body: String,
        mentions: Vec<String>,
        reply_to: Option<(String, EventId)>,
        priority: Option<InboxPriority>,
    },
    Await {
        previous_awaiting: Vec<String>,
        previous_caller_actionable: bool,
        requesters: Vec<String>,
        op_uid: Option<EventId>,
        by: Option<String>,
        at_ms: Option<u64>,
    },
    Escalate {
        previous_kind: String,
        op_uid: Option<EventId>,
        by: Option<String>,
        at_ms: Option<u64>,
    },
    Status {
        previous_status: ThreadStatus,
        op_uid: Option<EventId>,
        by: Option<String>,
        at_ms: Option<u64>,
        reason: Option<String>,
    },
    Retract {
        msg_uid: EventId,
        id: String,
        is_root: bool,
        author: String,
        op_uid: Option<EventId>,
        by: Option<String>,
        at_ms: Option<u64>,
        reason: Option<String>,
    },
    Restore {
        msg_uid: EventId,
        id: String,
        is_root: bool,
        author: String,
        body: String,
        mentions: Vec<String>,
        reply_to: Option<(String, EventId)>,
        op_uid: Option<EventId>,
        by: Option<String>,
        at_ms: Option<u64>,
        reason: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub(super) enum WatchAdvance {
    Message {
        thread_uid: EventId,
        msg_uid: EventId,
        ancestry_digest: Digest128,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Await {
        thread_uid: EventId,
        op_delivery: Option<(EventId, Digest128)>,
        awaiting: AwaitStateSnapshot,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Escalate {
        thread_uid: EventId,
        op_delivery: Option<(EventId, Digest128)>,
        compound_escalate_op: Option<EventId>,
        kind: String,
        kind_winner_id: Option<EventId>,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Status {
        thread_uid: EventId,
        status: ThreadStatus,
        status_winner_id: Option<EventId>,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Retract {
        thread_uid: EventId,
        msg_uid: EventId,
        is_root: bool,
        op_uid: Option<EventId>,
    },
    Restore {
        thread_uid: EventId,
        msg_uid: EventId,
        is_root: bool,
        ancestry_digest: Digest128,
        op_uid: Option<EventId>,
    },
}

pub(super) struct CollectBoardInput<'a> {
    pub(super) alias: &'a str,
    pub(super) prefix: &'a str,
    pub(super) projection: &'a BoardProjection,
    pub(super) caller: &'a BoardCaller,
    pub(super) current_project: Option<&'a str>,
    pub(super) filter: &'a WaitFilter,
    pub(super) stream_mode: StreamMode,
    pub(super) git_env: &'a Env,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OwnedActiveSync {
    pub(super) msg_uid: EventId,
    pub(super) is_root: bool,
    pub(super) retract_op: Option<EventId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SilentOpDelivery {
    pub(super) thread_uid: EventId,
    pub(super) op_id: EventId,
    pub(super) ancestry_digest: Digest128,
}

pub(super) struct CollectedBoard {
    pub(super) events: Vec<WatchEvent>,
    pub(super) silent_tracks: Vec<(EventId, WatchedThreadState)>,
    pub(super) owned_active_sync: Vec<(EventId, Vec<OwnedActiveSync>)>,
    pub(super) silent_op_deliveries: Vec<SilentOpDelivery>,
}

pub(super) fn thread_matches_filter(
    filter: &WaitFilter,
    board_key: &BoardKey,
    thread: &BoardThread,
) -> bool {
    match filter {
        WaitFilter::All | WaitFilter::Inbox => true,
        WaitFilter::Channel(ch) => thread.channel == *ch,
        WaitFilter::Thread {
            store_id,
            generation,
            thread_uid,
        } => {
            board_key.store_id == *store_id
                && board_key.generation == *generation
                && thread.uid == *thread_uid
        }
    }
}

pub(super) fn collect_board_events(
    input: &CollectBoardInput<'_>,
    state: &BoardWatchState,
) -> Result<CollectedBoard, Failure> {
    input.git_env.check().map_err(beadroll_store::Error::from)?;
    let ancestry = input.projection.ancestry();
    let coverage = ValidatedCoverage::validate_with_projection(&state.cursor, input.projection);
    let mut out = CollectedBoard {
        events: Vec::new(),
        silent_tracks: Vec::new(),
        owned_active_sync: Vec::new(),
        silent_op_deliveries: Vec::new(),
    };
    for (idx, thread) in input.projection.threads().values().enumerate() {
        if idx % 32 == 0 {
            input.git_env.check().map_err(beadroll_store::Error::from)?;
        }
        if !thread_matches_filter(input.filter, &state.key, thread) {
            continue;
        }
        diff::collect_thread_events(input, state, &coverage, ancestry, thread, &mut out);
    }
    Ok(out)
}
