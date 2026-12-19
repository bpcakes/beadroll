mod cursor_codec;
mod detect;

pub use cursor_codec::{
    BoardKey, BoardWatchState, MAX_WAIT_CURSOR_BYTES, WAIT_CURSOR_VERSION, WaitCursorFile,
    WaitFilter, WatchCursorError, WatchedThreadState, decode_wait_cursor_file,
    encode_wait_cursor_file,
};
pub use detect::{
    CollectBoardInput, CollectedBoard, RetractionFrontier, SeedBoardInput, WatchAdvance,
    WatchBaseline, WatchEvent, WatchEventPayload, apply_owned_active_sync_in_memory,
    apply_owned_active_sync_monotonic, apply_watch_advance, apply_watch_advances_monotonic,
    collect_board_events, seed_board_watch_state,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamMode {
    SingleBatch,
    Stream,
}
