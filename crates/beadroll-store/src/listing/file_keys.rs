use std::path::PathBuf;
use std::thread;

use super::Keys;
use crate::memo::FileKey;

const FIRST_HELPER: usize = 256;
const SECOND_HELPER: usize = 2048;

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

pub(super) fn snapshot(files: &[PathBuf], spare: usize) -> Keys {
    let count = lanes(files.len(), spare);
    if count < 2 {
        return read(files).collect();
    }
    thread::scope(|scope| {
        let mut chunks = files.chunks(files.len().div_ceil(count));
        let first = chunks.next().unwrap_or_default();
        let jobs: Vec<_> = chunks
            .map(|chunk| {
                let worker = thread::Builder::new()
                    .name("bead-keys".into())
                    .spawn_scoped(scope, || read(chunk).collect::<Vec<_>>())
                    .ok();
                (chunk, worker)
            })
            .collect();

        let mut keys = Vec::with_capacity(files.len());
        keys.extend(read(first));
        for (chunk, worker) in jobs {
            match worker.and_then(|worker| worker.join().ok()) {
                Some(part) => keys.extend(part),
                None => keys.extend(read(chunk)),
            }
        }
        keys.into()
    })
}

#[cfg(test)]
mod tests {
    use super::{FIRST_HELPER, SECOND_HELPER, lanes, read, snapshot};
    use crate::{LockState, listing::Claims};
    use std::path::PathBuf;
    use std::sync::Arc;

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
}
