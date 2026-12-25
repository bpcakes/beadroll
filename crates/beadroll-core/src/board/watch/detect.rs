mod advance;
mod diff;
mod invalidation;
mod seed;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_mine;
#[cfg(test)]
mod tests_mine_escalations;
#[cfg(test)]
mod tests_mine_history;
#[cfg(test)]
mod tests_mine_lifecycle;
#[cfg(test)]
mod tests_mine_transitions;

use crate::board::{
    AwaitAnswerKind, BoardCaller, BoardMessage, BoardProjection, BoardThread, Digest128,
    InboxPriority, ThreadStatus, ValidatedCoverage,
};
use crate::id::EventId;

pub use advance::{
    apply_owned_active_sync_in_memory, apply_owned_active_sync_monotonic, apply_watch_advance,
    apply_watch_advances_monotonic,
};
pub use seed::{SeedBoardInput, WatchBaseline, seed_board_watch_state};

use super::cursor_codec::{
    AwaitStateSnapshot, BoardKey, BoardWatchState, WaitFilter, WatchedThreadState,
};
use crate::board::watch::StreamMode;

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub board_alias: String,
    pub board_key: BoardKey,
    pub thread_uid: EventId,
    pub thread_id: String,
    pub channel: String,
    pub kind: String,
    pub status: ThreadStatus,
    pub root_retracted: bool,
    pub awaiting: Vec<String>,
    pub caller_actionable: bool,
    pub caller_handoffs: Option<AwaitAnswerKind>,
    pub payload: WatchEventPayload,
    pub advance: WatchAdvance,
    pub sort_priority: InboxPriority,
    pub sort_event_id: EventId,
}

#[derive(Clone, Debug)]
pub enum WatchEventPayload {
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
pub struct MessageAdvance {
    thread_uid: EventId,
    message: RetractionFrontier,
    ancestry_digest: Digest128,
    initial_thread_state: Option<WatchedThreadState>,
}

#[derive(Clone, Debug)]
pub enum WatchAdvance {
    Message(MessageAdvance),
    Await {
        thread_uid: EventId,
        op_delivery: Option<(EventId, Digest128)>,
        awaiting: AwaitStateSnapshot,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Escalate {
        thread_uid: EventId,
        op_delivery: Option<(EventId, Digest128)>,
        delivered_escalate_ops: Vec<(EventId, Digest128)>,
        kind: String,
        kind_winner_id: Option<EventId>,
        kind_frontier: Vec<EventId>,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Status {
        thread_uid: EventId,
        status: ThreadStatus,
        status_winner_id: Option<EventId>,
        status_frontier: Vec<EventId>,
        initial_thread_state: Option<WatchedThreadState>,
    },
    Retract {
        thread_uid: EventId,
        message: RetractionFrontier,
    },
    Restore {
        thread_uid: EventId,
        message: RetractionFrontier,
        ancestry_digest: Digest128,
    },
    SuppressedRestore {
        thread_uid: EventId,
        message: RetractionFrontier,
    },
}

pub struct CollectBoardInput<'a> {
    pub alias: &'a str,
    pub prefix: &'a str,
    pub projection: &'a BoardProjection,
    pub caller: &'a BoardCaller,
    pub current_project: Option<&'a str>,
    pub filter: &'a WaitFilter,
    pub stream_mode: StreamMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetractionFrontier {
    msg_uid: EventId,
    is_root: bool,
    heads: Vec<EventId>,
}

impl From<&BoardMessage> for RetractionFrontier {
    fn from(message: &BoardMessage) -> Self {
        Self {
            msg_uid: message.uid,
            is_root: message.is_root(),
            heads: seed::id_map_keys(&message.retract_heads),
        }
    }
}

pub struct CollectedBoard {
    pub events: Vec<WatchEvent>,
    pub silent_tracks: Vec<(EventId, WatchedThreadState)>,
    pub owned_active_sync: Vec<(EventId, Vec<RetractionFrontier>)>,
    pub silent_advances: Vec<WatchAdvance>,
}

fn thread_matches_filter(filter: &WaitFilter, board_key: &BoardKey, thread: &BoardThread) -> bool {
    match filter {
        WaitFilter::All | WaitFilter::Inbox | WaitFilter::InboxMine => true,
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

pub fn collect_board_events<E>(
    input: &CollectBoardInput<'_>,
    state: &BoardWatchState,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<CollectedBoard, E> {
    check()?;
    let ancestry = input.projection.ancestry();
    let coverage = ValidatedCoverage::validate_with_projection(&state.cursor, input.projection);
    let mut out = CollectedBoard {
        events: Vec::new(),
        silent_tracks: Vec::new(),
        owned_active_sync: Vec::new(),
        silent_advances: Vec::new(),
    };
    for (idx, thread) in input.projection.threads().values().enumerate() {
        if idx % 32 == 0 {
            check()?;
        }
        if !thread_matches_filter(input.filter, &state.key, thread) {
            continue;
        }
        diff::collect_thread_events(input, state, &coverage, ancestry, thread, &mut out);
    }
    Ok(out)
}
