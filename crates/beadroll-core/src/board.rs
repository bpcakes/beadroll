pub mod ancestry;
mod apply;
pub mod awaiting;
mod batch;
pub mod choice;
pub mod cursor;
pub mod details;
pub mod digest;
pub mod event;
pub mod grammar;
pub mod journal;
mod link;
pub mod manifest;
#[cfg(any(test, feature = "board-oracle"))]
#[doc(hidden)]
pub mod oracle;
mod order;
mod parse;
pub mod rekey;
pub mod snapshot;
pub mod state;
pub mod watch;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_admission;
#[cfg(test)]
mod tests_awaiting;
#[cfg(test)]
mod tests_awaiting_scale;
#[cfg(test)]
mod tests_choice;
#[cfg(test)]
mod tests_details;
#[cfg(test)]
mod tests_differential;
#[cfg(test)]
mod tests_invariants;
#[cfg(test)]
mod tests_replay;
#[cfg(test)]
mod tests_replay_scale;
#[cfg(test)]
mod tests_scale;
#[cfg(test)]
mod tests_snapshot;

pub use ancestry::{BoardAncestry, BoardChainId, PlacedEvent, PlacedKind};
pub use awaiting::{
    ActionableSummary, ActionableTag, AwaitOpKind, AwaitOpRecord, AwaitTag, HandoffKind,
    ThreadAwaiting, recompute_awaiting,
};
pub use batch::{BatchError, BoardBatch, encode_board_batch};
pub use cursor::{
    AwaitKindTag, BASELINE_WINDOW_MS, BOARD_CURSOR_VERSION, BoardCaller, BoardCursor,
    BoardInboxDelta, BoardInboxInput, CallerOwnership, CursorError, DEFAULT_INBOX_LIMIT,
    DEFAULT_MAX_DEFERRED_PER_THREAD, DEFAULT_MAX_UNASSIGNED_UNKNOWN, DeliveryCaps, DepDigest,
    HeadRef, INBOX_BODY_BUDGET_BYTES, InboxItem, InboxItemKind, InboxLimit, InboxOptions,
    InboxPlan, InboxPriority, InboxScope, ThreadContext, ThreadCursor, ThreadDeliveryDelta,
    ThreadUnseen, ValidatedCoverage, caller_hash, classify_standalone_await_tag,
    count_thread_unseen, is_unseen_event, maximal_ids, message_priority, plan_board_inbox,
    plan_board_inbox_scoped, plan_multi_board_inbox, plan_multi_board_inbox_scoped,
    resolve_flaw_thread, thread_is_mine, truncate_utf8_preview,
};
pub use details::{MessageDetails, QuestionOption};
pub use digest::Digest128;
pub use event::{
    ActorMeta, AwaitAnswerKind, BoardDiagnostic, BoardEvent, BoardOp, ClearAwaiting,
    DEFAULT_THREAD_KIND, EncodeError, MessageAwaitDelta, RetractState, ThreadAwaitDelta,
    ThreadStatus, TroubleKind, encode_board_event, validate_requested_handles,
};
pub use grammar::{
    BOARD_MAX_BODY_BYTES, BOARD_MAX_CHANNEL_BYTES, BOARD_MAX_DEPS, BOARD_MAX_EVENT_BYTES,
    BOARD_MAX_REASON_BYTES, BOARD_MAX_REQUESTED_HANDLES, IdLookupError, REPLY_SHORT_ID_MIN_LEN,
    ShortIdTable, THREAD_SHORT_ID_MIN_LEN, TargetError, TargetMatch, extract_mentions,
    is_lower_b36, is_valid_board_channel, is_valid_board_mention, looks_like_reply_id,
    looks_like_thread_id, short_id_digest,
};
pub use journal::BoardJournal;
pub use link::BoardLink;
pub use manifest::{
    BOARD_FORMAT, BOARD_KIND_CURRENT, BOARD_KIND_DRAFT, BOARD_KIND_FROZEN, BoardManifest,
    BoardManifestError, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF, board_store_id,
    is_valid_board_alias, is_valid_board_handle, is_valid_board_kind, is_valid_board_prefix,
    is_valid_board_ref, is_valid_board_workspace,
};
pub use rekey::{
    BoardRekeyPlan, CandidateLine, CandidateOrigin, OldSegmentTruncate, QuarantinedLine,
    RekeyedEvent, ReplicaSegmentDiff, ReplicaSegmentRelation, SegmentData, diff_replica_segments,
    plan_board_rekey,
};
pub use snapshot::BOARD_PROJECTION_ENCODING;
pub use state::{
    BoardCauses, BoardMessage, BoardProjection, BoardThread, KindHead, MessageRetraction,
    PendingItem, RetractHead, StatusHead, kind_rank,
};
