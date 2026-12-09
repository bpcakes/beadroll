mod actor;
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
mod projection;
mod recap;
mod settings;
#[cfg(test)]
mod testing;
mod workspace;

pub use actor::{Actor, Holder, Label, OtherThreads, detect_actor, nearest_harness};
pub use beadroll_core::id::is_replica_id;
pub use discover::{
    checked_config, derived_shaped, find_workspace, moved_workspaces, tracked_config_warning,
    workspaces_named,
};
pub use elsewhere::{Elsewhere, elsewhere};
pub use error::{Error, git_code};
pub use failpoint::{Action, CrashHooks, Failpoints, Fired, POINTS, kill_self};
pub use fs::{
    FileMode, PreparedAtomic, Unflushed, Unreadable, dir_entries, flush_parent, fsync, glob_ending,
    has_suffix, json_text, os_error_str, prepare_atomic, private_dir, private_dirs, read,
    read_json_text, utf8_error, write_atomic, write_atomic_unflushed,
};
pub use history::history;
pub use identity::{ensure_replica_id, hex_token, machine_aliases, replica_id, uuid7};
pub use journal::{
    AttemptTarget, CheckedAttemptTarget, PendingLoaded, StrictJournal, ViewError, active_segment,
    append_events, check_attempt_target, check_journal_destinations, claim_files, claim_keys,
    complete_prefix, drop_unlanded, encode_events, extend_segment, load_journal,
    load_journal_strict, load_pending, load_pending_files, load_pending_files_into, pending_dir,
    pending_files, pending_files_strict, pending_listed, pending_paths, read_attempt,
    receipt_files, receipt_files_strict, remove, repair_tail, segment_files, sweep_pending,
    validated_attempt_path, view, view_outline, write_attempt_file,
};
pub use landed::DefaultBranch;
pub use memo::{FileKey, FileKeyParts, Memo, memo_path};
pub use place::{capture_where, merged_into_default, object_format};
pub use projection::{
    Sourced, extend_appended, extend_projection, projection, projection_hydrated,
    projection_replayed, projection_sourced, read_texts,
};
pub use recap::{Found, Mark, RecapCursor, Unusable, home_stores};
pub use settings::{Clock, NET_TIMEOUT, ROTATE_BYTES, Settings, join_path, normalize_path};
pub use workspace::{
    Endpoint, LockState, MetadataRead, PublicationState, REMOTE_REF, RemoteSource, Workspace,
    WorkspaceLock, published_to, relative, relative_name, remembered,
};
