//! The machine-local store: explicit settings, BEAD_HOME files and
//! permissions, atomic writes, journals and pending attempts, journal memo, identity, aliases,
//! workspace discovery, remote resolution, actors and command views.
//!
//! Ambient environment, directory and clock values arrive through [`Settings`]. Store directories
//! are mode `0700` and files `0600`; Format 1 files flush with `fsync(2)`, and so does the
//! directory each is renamed, linked or created in, and each store directory made, so that a write
//! that returned survives a power loss as far as `fsync(2)` reaches (a macOS drive's cache is
//! beyond it). Disposable build-scoped caches (`projection`,
//! `projection-texts`, `history`) use checksummed atomic replacements without either `fsync` and
//! fall back to journal replay on any mismatch; the journal memo flushes its file but not its
//! directory. [`WorkspaceLock`] unlocks its `flock` before descriptor close and clears cached claim
//! listings at lock boundaries.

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
    ViewError, active_segment, append_events, attempt_path, claim_files, claim_keys,
    complete_prefix, drop_unlanded, encode_events, extend_segment, load_journal, load_pending,
    pending_dir, pending_files, pending_listed, pending_paths, read_attempt, receipt_files, remove,
    repair_tail, segment_files, sweep_pending, view, view_outline, write_attempt_file,
    write_attempt_file_unflushed,
};
pub use landed::DefaultBranch;
pub use memo::{FileKey, Memo, memo_path};
pub use place::{capture_where, merged_into_default, object_format};
pub use projection::{
    Sourced, extend_appended, extend_projection, projection, projection_sourced, read_texts,
};
pub use recap::{Found, Mark, RecapCursor, Unusable, home_stores};
pub use settings::{Clock, NET_TIMEOUT, ROTATE_BYTES, Settings, join_path, normalize_path};
pub use workspace::{
    Endpoint, LockState, MetadataRead, PublicationState, REMOTE_REF, RemoteSource, Workspace,
    WorkspaceLock, published_to, relative, relative_name, remembered,
};
