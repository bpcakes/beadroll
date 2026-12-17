use std::thread;

use beadroll_core::projection::{IssueGroup, decode_state, decode_state_with};
use beadroll_core::state::State;

pub(super) fn decode(bytes: &[u8], spare: usize) -> Option<State> {
    if spare == 0 {
        return decode_state(bytes).ok();
    }
    decode_state_with(bytes, spare, |groups, keys| {
        let width = groups.len().div_ceil(spare.saturating_add(1));
        thread::scope(|scope| {
            let mut chunks = groups.chunks(width.max(1));
            let first = chunks.next().unwrap_or_default();
            let key_job = keys.and_then(|key| {
                thread::Builder::new()
                    .name("bead-keys".into())
                    .spawn_scoped(scope, || key.decode())
                    .ok()
            });
            let workers: Vec<_> = chunks
                .filter_map(|chunk| {
                    thread::Builder::new()
                        .name("bead-issues".into())
                        .stack_size(8 * 1024 * 1024)
                        .spawn_scoped(scope, || chunk.iter().for_each(IssueGroup::decode))
                        .ok()
                })
                .collect();
            first.iter().for_each(IssueGroup::decode);
            if let Some(keys) = key_job {
                let _ = keys.join();
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
    })
    .ok()
}
