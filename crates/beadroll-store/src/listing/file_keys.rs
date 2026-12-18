use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use super::Keys;
use crate::memo::FileKey;

const FIRST_HELPER: usize = 256;
const SECOND_HELPER: usize = 2048;

#[cfg(test)]
thread_local! {
    static LAST_HELPERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_helpers() {
    LAST_HELPERS.set(0);
}

#[cfg(test)]
fn record_helpers(count: usize) {
    LAST_HELPERS.set(count);
}

#[cfg(test)]
fn last_helpers() -> usize {
    LAST_HELPERS.get()
}

fn lanes(n: usize, spare: usize) -> usize {
    let helpers = if n < FIRST_HELPER {
        0
    } else if n < SECOND_HELPER {
        1
    } else {
        2
    };
    spare.min(helpers) + 1
}

fn read(files: &[PathBuf]) -> impl Iterator<Item = Option<FileKey>> {
    files.iter().map(|file| FileKey::of(file))
}

fn fill(files: &[PathBuf], slots: &mut [Option<FileKey>]) {
    for (file, slot) in files.iter().zip(slots) {
        *slot = FileKey::of(file);
    }
}

fn completed(worker: std::io::Result<thread::ScopedJoinHandle<'_, ()>>) -> bool {
    worker.ok().and_then(|worker| worker.join().ok()).is_some()
}

fn spawn_helper<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    chunk: &'env [PathBuf],
    out: &'env mut [Option<FileKey>],
) -> std::io::Result<thread::ScopedJoinHandle<'scope, ()>> {
    thread::Builder::new()
        .name("bead-keys".into())
        .spawn_scoped(scope, move || fill(chunk, out))
}

pub(super) fn snapshot(files: &[PathBuf], spare: usize) -> Keys {
    snapshot_with(files, spare, spawn_helper)
}

fn snapshot_with<S>(files: &[PathBuf], spare: usize, mut spawn: S) -> Keys
where
    S: for<'scope, 'env> FnMut(
        &'scope thread::Scope<'scope, 'env>,
        &'env [PathBuf],
        &'env mut [Option<FileKey>],
    ) -> std::io::Result<thread::ScopedJoinHandle<'scope, ()>>,
{
    let count = lanes(files.len(), spare);
    if count < 2 {
        #[cfg(test)]
        record_helpers(0);
        return read(files).collect();
    }
    let mut keys: Keys = std::iter::repeat_n(None, files.len()).collect();
    let Some(slots) = Arc::get_mut(&mut keys) else {
        #[cfg(test)]
        record_helpers(0);
        return read(files).collect();
    };
    let width = files.len().div_ceil(count);
    let mut failed = Vec::new();
    thread::scope(|scope| {
        let mut pairs = files.chunks(width).zip(slots.chunks_mut(width));
        let first = pairs.next();
        let mut offset = first.as_ref().map_or(0, |(chunk, _)| chunk.len());
        let jobs: Vec<_> = pairs
            .map(|(chunk, out)| {
                let start = offset;
                offset += chunk.len();
                let worker = spawn(scope, chunk, out);
                (start..offset, worker)
            })
            .collect();
        #[cfg(test)]
        record_helpers(jobs.iter().filter(|(_, worker)| worker.is_ok()).count());
        if let Some((chunk, out)) = first {
            fill(chunk, out);
        }
        for (range, worker) in jobs {
            if !completed(worker) {
                failed.push(range);
            }
        }
    });
    for range in failed {
        if let (Some(chunk), Some(out)) = (files.get(range.clone()), slots.get_mut(range)) {
            fill(chunk, out);
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::{
        FIRST_HELPER, SECOND_HELPER, lanes, last_helpers, read, snapshot, snapshot_with,
        spawn_helper,
    };
    use crate::{FileKey, LockState, Settings, claim_keys, listing::Claims};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn caller_and_helpers_are_bounded_by_work_and_processor_budget() {
        for spare in [0, 1, 2, 3, 10, usize::MAX] {
            assert!(lanes(FIRST_HELPER - 1, spare) < 2);
            assert_eq!(lanes(FIRST_HELPER, spare), spare.min(1) + 1);
            assert_eq!(lanes(SECOND_HELPER - 1, spare), spare.min(1) + 1);
            assert_eq!(lanes(SECOND_HELPER, spare), spare.min(2) + 1);
            assert_eq!(lanes(usize::MAX, spare), spare.min(2) + 1);
        }
    }

    #[test]
    fn missing_files_and_repeated_paths_keep_their_positions() {
        let home = tempfile::tempdir().unwrap();
        let names = ["left", "missing", "right"].map(|file| home.path().join(file));
        std::fs::write(&names[0], b"a").unwrap();
        std::fs::write(&names[2], b"ab").unwrap();
        let files: Vec<_> = names.into_iter().cycle().take(SECOND_HELPER + 5).collect();
        for n in [0, 1, FIRST_HELPER - 1, FIRST_HELPER, files.len()] {
            let subset = &files[..n];
            let expected: Vec<_> = read(subset).collect();
            for spare in [0, 1, 2, usize::MAX] {
                assert_eq!(&*snapshot(subset, spare), expected);
            }
        }
    }

    #[test]
    fn unlocked_reads_leave_pending_writes_and_locked_keys_alone() {
        let home = tempfile::tempdir().unwrap();
        let files: Arc<[PathBuf]> = (0..FIRST_HELPER + 1)
            .map(|i| home.path().join(format!("{i:06}")))
            .collect();
        let mut claims = Claims::default();
        let first = claims.keys(&files, LockState::Locked, 2);
        assert!(first.iter().all(Option::is_none));
        assert!(Arc::ptr_eq(
            &first,
            &claims.keys(&files, LockState::Locked, 2)
        ));

        let index = FIRST_HELPER / 2 + 1;
        std::fs::write(&files[index], b"new").unwrap();
        claims.forget(&files[index]);
        let outside = claims.keys(&files, LockState::Unlocked, 2);
        assert!(outside[index].is_some());
        assert_eq!(claims.identities(), files.len() - 1);
        let fresh = claims.keys(&files, LockState::Locked, 2);
        assert_eq!(outside, fresh);
        assert_eq!(claims.identities(), files.len());
        assert!(Arc::ptr_eq(
            &fresh,
            &claims.keys(&files, LockState::Locked, 2)
        ));
    }

    #[test]
    fn failed_helper_start_and_panic_fall_back_to_caller_in_order() {
        let home = tempfile::tempdir().unwrap();
        let names = ["left", "missing", "right"].map(|file| home.path().join(file));
        std::fs::write(&names[0], b"a").unwrap();
        std::fs::write(&names[2], b"ab").unwrap();
        let stale = FileKey::of(&names[2]);
        let files: Vec<_> = names.into_iter().cycle().take(SECOND_HELPER + 5).collect();
        let expected: Vec<_> = read(&files).collect();

        let all_failed = snapshot_with(&files, 2, |_scope, _chunk, _out| {
            Err(std::io::Error::other("helper start failed"))
        });
        assert_eq!(last_helpers(), 0);
        assert_eq!(&*all_failed, expected);

        let mut index = 0usize;
        let mixed_panic = snapshot_with(&files, 2, |scope, chunk, out| {
            let current = index;
            index += 1;
            if current == 0 {
                spawn_helper(scope, chunk, out)
            } else {
                thread::Builder::new().spawn_scoped(scope, move || {
                    for slot in out.iter_mut().take(3) {
                        *slot = stale;
                    }
                    std::panic::resume_unwind(Box::new(()));
                })
            }
        });
        assert_eq!(last_helpers(), 2);
        assert_eq!(&*mixed_panic, expected);

        let mut index = 0usize;
        let start_fail_and_panic = snapshot_with(&files, 2, |scope, _chunk, out| {
            let current = index;
            index += 1;
            if current == 0 {
                Err(std::io::Error::other("first helper failed"))
            } else {
                thread::Builder::new().spawn_scoped(scope, move || {
                    if let Some(slot) = out.first_mut() {
                        *slot = stale;
                    }
                    std::panic::resume_unwind(Box::new(()));
                })
            }
        });
        assert_eq!(last_helpers(), 1);
        assert_eq!(&*start_fail_and_panic, expected);
    }

    #[test]
    fn claim_keys_forwards_worker_budget_across_thresholds_and_cache_states() {
        let home = tempfile::tempdir().unwrap();
        let existing = home.path().join("present.json");
        std::fs::write(&existing, b"{}\n").unwrap();
        let make_files = |n: usize| -> Arc<[PathBuf]> {
            (0..n)
                .map(|i| {
                    if i % 2 == 0 {
                        existing.clone()
                    } else {
                        home.path().join(format!("missing-{i}.json"))
                    }
                })
                .collect()
        };

        let mut serial_settings = Settings::at_home(home.path(), None);
        serial_settings.prepare_workers = 0;
        let serial_ws = crate::testing::workspace(serial_settings, "serial");
        let many = make_files(SECOND_HELPER);
        let serial_keys = claim_keys(&serial_ws, &many);
        assert_eq!(last_helpers(), 0);

        let mut settings = Settings::at_home(home.path(), None);
        settings.prepare_workers = 8;
        let ws = crate::testing::workspace(settings, "parallel");

        for (count, expected_helpers) in [
            (FIRST_HELPER - 1, 0),
            (FIRST_HELPER, 1),
            (SECOND_HELPER - 1, 1),
            (SECOND_HELPER, 2),
        ] {
            let subset = make_files(count);
            let keys = claim_keys(&ws, &subset);
            assert_eq!(last_helpers(), expected_helpers, "count={count}");
            assert_eq!(&*keys, &serial_keys[..count]);
        }

        let _guard = ws.lock().unwrap();
        let empty: Arc<[PathBuf]> = Arc::from([]);
        assert!(claim_keys(&ws, &empty).is_empty());
        assert_eq!(last_helpers(), 0);
        ws.forget_claims(&existing);

        let bootstrapped = claim_keys(&ws, &many);
        assert_eq!(
            last_helpers(),
            2,
            "fresh listing after empty locked cache uses parallel helpers"
        );
        assert_eq!(bootstrapped, serial_keys);

        let reused = claim_keys(&ws, &many);
        assert_eq!(last_helpers(), 0, "locked cache reuse starts no helpers");
        assert!(Arc::ptr_eq(&bootstrapped, &reused));

        ws.forget_claims(&existing);
        let merged = claim_keys(&ws, &many);
        assert_eq!(
            last_helpers(),
            0,
            "incremental merge of populated cache starts no helpers"
        );
        assert_eq!(merged, serial_keys);
    }
}
