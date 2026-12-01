//! The pure core of bead: tracker reading and derivation without filesystem access, processes,
//! clock or environment. Replay is total (unreadable or unfamiliar inputs are quarantined or
//! reported, never panicked on) and deterministic (no hash-map order reaches output or state).
//!
//! - [`json`] and [`text`]: stored-data and output contracts.
//! - [`id`], [`time`] and [`key`]: event ids, timestamps and issue keys.
//! - [`event`] and [`op`]: validation and typed operations, including [`op::IntegerField`].
//! - [`journal`] and [`order`]: journal settling and causal order.
//! - [`recap`]: what `bead recap` shows of a journal, and the frontier it keeps.
//! - [`replay`], [`state`] and [`projection`]: current state and incremental replay.
//! - [`query`] and [`view`]: readiness, conflicts, cycles and issue presentation.
//! - [`export`] and [`import`]: Beads JSONL conversion.
//! - [`published`]: published trees and manifest validation.
//! - [`snapshot`]: one journal read with its replayed state and recap selections bound to it.
//! - [`history`]: the metadata of settled events that `log` and `recap` display.
//! - [`configuration`] and [`metadata`]: the tracked configuration and a store's metadata, read
//!   with their types.
//! - [`code`]: wire error codes.
//!
//! # Reading from Rust
//!
//! External consumers read a coordination ref's tree via [`published::Tree::read`] and
//! [`published::Tree::snapshot`], which settles and replays the journal once into an immutable
//! `Send + Sync` [`snapshot::Snapshot`] providing Beads export, causal knowledge, and bound
//! [`snapshot::Recap`] cursors. Direct journal readers obtain [`journal::SettledJournal`] via
//! [`journal::Journal::settled_view`]; complete export requires [`state::State::hydrated`], and
//! selective long-field/detail reads on cached outlines require [`state::Issue::hydrated`] (or
//! [`state::Issue::read_field`] for short fields). Projections advance via
//! [`projection::Projection::prepare_extension`] and persist via
//! [`projection::Projection::prepare_append`] or [`projection::Projection::prepare_rewrite`],
//! calling [`projection::Writeback::written`] only after durable storage writes succeed.

pub mod code;
pub mod configuration;
pub mod event;
pub mod export;
pub mod history;
pub mod id;
pub mod import;
pub mod journal;
pub mod json;
pub mod key;
pub mod metadata;
pub mod op;
pub mod order;
pub mod projection;
pub mod published;
pub mod query;
pub mod recap;
pub mod replay;
pub mod snapshot;
pub mod state;
pub mod text;
pub mod time;
pub mod view;
mod work;
