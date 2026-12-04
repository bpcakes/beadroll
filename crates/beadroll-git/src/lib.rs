//! The only crate that starts git, always invoking the `git` binary rather than a library so
//! repository rules, hooks, transports and object formats match the user's git. It owns process
//! sessions, timeout handling (killing the process group on a fetch timeout, and only the client
//! on a push timeout so uncertain pushes settle through the protocol), persistent object readers
//! and writers (falling back to standalone `git` on [`NoAnswer`]), checkout facts, transport
//! environments, push and damage classification, URL normalization and lenient path resolution.
//!
//! Every process runs in an explicit [`Env`]; this crate reads no ambient environment, working
//! directory or clock. [`Checkout`] caches only immutable repository facts (toplevel, common dir,
//! object format), querying origin URLs, transport settings and `HEAD` afresh.

mod alongside;
mod checkout;
mod classify;
mod env;
mod error;
mod format;
mod hash;
mod objects;
mod path;
mod runner;
mod session;
mod signal;
#[cfg(test)]
mod testing;
mod text;
mod tree;
mod url;
mod writers;

pub use checkout::{Checkout, Fact, HeadAnswers, ORIGIN_KEYS, head_and_branch};
pub use classify::{
    PushOutcome, local_damage, lost_to_other_fetch, push_outcome, remote_lacks_objects,
};
pub use env::{
    REPO_LOCATION_ENV, SYNC_REPO_CONFIG, TRANSPORT_KEYS, sync_env, transport_config,
    transport_settings, with_settings,
};
pub use error::{Error, IoError, strerror};
pub use format::{StoredFormat, stored_format};
pub use objects::{
    FileKind, ListedFile, Object, Objects, TreeListing, batch_answers, is_object_name, list_tree,
    list_tree_with_subtrees, root_tree,
};
pub use path::{exists, realpath};
pub use runner::{Ended, Env, Git, KillScope, Output, Stopped};
pub use session::NoAnswer;
pub use tree::blob_tree_id;
pub use url::{is_local_path, normalize_remote, strip_text_bytes, without_password};
pub use writers::{Hasher, Refs, Trees, path_line};
