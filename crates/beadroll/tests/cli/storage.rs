//! Storage tests: segments, torn tails, rotation, reader/writer races, machine identity and the
//! directory flushes that make an install survive a power loss.

mod concurrent_storage;
mod history;
mod installs_flush_their_directory;
mod projection;
