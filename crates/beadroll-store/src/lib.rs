mod actor;
mod boards;
mod discover;
mod elsewhere;
mod error;
mod failpoint;
mod fs;
mod history;
mod identity;
mod journal;
mod landed;
pub mod layout;
mod listing;
mod memo;
mod place;
mod project;
mod projection;
mod recap;
mod settings;
#[cfg(test)]
mod testing;
mod view;
mod workspace;

pub use actor::{
    Actor, EnvPs, Holder, Label, OtherThreads, detect_actor, nearest_harness,
    nearest_harness_in_env, nearest_nested_harness, run_ps_in_env,
};
pub use beadroll_core::configuration::Configuration;
pub use boards::{
    AliasChoice, BoardActorOptions, BoardBinding, BoardConfigError, BoardIdentity,
    BoardIdentityMode, BoardLockStatus, BoardMeta, BoardReadSnapshot, BoardRegistry,
    BoardRegistryLock, BoardRequestScope, BoardRequestTokens, BoardSnoozes, BoardStore,
    BoardTransportLock, BoardWsLock, ColdReplayPolicy, ForceMode, ForgetTarget, HarnessLookup,
    HarnessProbe, InstallOutcome, InstallRequest, LeaveOutcome, LockedCursorFile, PinnedCursorDir,
    PublishedPin, PublishedState, ReattachOutcome, ReattachRebind, ReattachRequest, RegistryEntry,
    RekeyClearUncertain, RekeyRecoveryReport, RekeyStageSpec, RetainedStore,
    SESSION_CURSOR_MAX_AGE_MS, SegmentDigest, SetDefault, StagedBoardDir, StagedQuarantineFile,
    TerminalPresence, UncertainPush, append_board_events_locked, board_lock_status,
    board_projection_path, board_segment_files, boards_root, bounded_board_archive_base,
    commit_board_inbox_delivery_locked, commit_board_inbox_delivery_with_caps_locked,
    cursor_file_name, cursors_dir, default_alias_for_remote, derive_board_actor, forget_board,
    git_blob_oid, git_blob_oid_of_path, has_pending_rekey_in_dir, inspect_recovery_artifacts,
    is_board_last_sync_fresh, is_board_pull_fresh, leave_alias, list_retained_stores,
    load_board_cursor_locked, load_board_cursor_readonly, load_board_projection_locked_into,
    load_board_projection_readonly, load_board_snapshot_readonly,
    load_board_snapshot_readonly_reusing, load_board_snapshot_readonly_with_policy,
    load_board_snapshot_with_anchor_readonly, parse_store_dir_name,
    prune_stale_session_cursors_locked, read_board_replica_segments_with_repair_nofollow,
    read_board_replica_segments_with_repair_nofollow_into,
    read_board_segments_with_repair_nofollow, read_board_segments_with_repair_nofollow_into,
    reattach_retained_store, record_hook_pull_attempt, recover_rekey_locked,
    rekey_cleanup_dir_name, rekey_stage_dir_name, save_board_cursor_locked, slugify_board_handle,
    stage_rekey_locked, validate_board_ssh_command,
};
pub use boards::{PinnedBoardEvents, pin_board_events};
pub use discover::{
    derived_shaped, find_local_workspace, find_workspace, moved_workspaces, origin_name,
    tracked_config_warning, workspaces_named,
};
pub use elsewhere::{Elsewhere, elsewhere};
pub use error::{Error, git_code};
pub use failpoint::{Failpoints, Fired};
pub use fs::{
    FileMode, LockCreate, LockIdentity, LockedFile, OwnerLock, PreparedAtomic, Unflushed,
    Unreadable, dir_entries, flush_parent, glob_ending, has_suffix, json_text, prepare_atomic,
    private_dir, private_dirs, read, read_json_text, write_atomic, write_atomic_unflushed,
};
pub use history::history;
pub use identity::{
    ensure_replica_id, hex_token, machine_aliases, replica_id, uuid7, uuid7_at_millis,
};
pub use journal::{
    AttemptPayload, AttemptTarget, BOARD_MAX_EVENT_BYTES, BoardTail, CheckedAttemptTarget,
    PendingLoaded, active_segment, append_events, check_attempt_target, check_journal_destinations,
    claim_files, claim_keys, classify_board_tail, complete_board_prefix, complete_prefix,
    drop_unlanded, encode_events, ensure_pending_writable, extend_segment, load_journal,
    load_journal_strict_into, load_pending, load_pending_files, load_pending_files_into,
    pending_dir, pending_files, pending_paths, read_attempt, receipt_files, remove,
    repair_board_tail, repair_tail, segment_files, sweep_pending, validated_attempt_path,
    write_attempt_file,
};
pub use landed::{
    ClaimGitStatus, ClaimQuery, ClaimStatusReport, CommitMessage, DefaultBranch, DefaultRefInfo,
    FIRST_PARENT_WINDOW, FirstParentHistory, HistoryBound, HistoryCompleteness, LandedCommit,
    PostMergeAhead, RefLocation,
};
pub use memo::{FileKey, Memo, memo_path};
pub use place::{
    capture_where, current_branch, merged_into_default, object_format, recent_commits,
};
pub use project::{
    MAX_HANDLE_BYTES, ProjectConfigSnapshot, current_project, current_project_for_agent,
    slugify_project,
};
pub use projection::{
    Sourced, extend_appended, projection, projection_hydrated, projection_replayed,
    projection_sourced, read_texts,
};
pub use recap::{Found, Mark, RecapCursor, Unusable, home_stores};
pub use settings::{Clock, ROTATE_BYTES, Settings, normalize_path};
pub use view::{
    StoreView, ViewError, projection_selecting, view, view_after_write, view_issues, view_outline,
    view_selecting, view_written_selecting,
};
pub use workspace::{
    Endpoint, LockState, MetadataRead, NonEmptyUrl, PublicationState, REMOTE_REF, RemoteSource,
    SyncMeta, Workspace, WorkspaceLock, published_to, published_to_checked, relative,
    relative_name, remembered,
};
