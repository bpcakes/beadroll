use std::{io, thread};

use beadroll_core::projection::{CachedState, Encoded, Projection};

const MIN_PART: usize = 1024 * 1024;

fn overlap(state_len: usize, index_len: u64, spare: usize) -> bool {
    // Leave room for the index reader to run a second checksum pass.
    spare >= 2 && state_len >= MIN_PART && index_len >= MIN_PART as u64
}

pub(super) fn decode(
    state: Vec<u8>,
    index_len: u64,
    spare: usize,
    mut read_index: impl FnMut() -> Option<Vec<u8>> + Send,
) -> Option<Projection> {
    if !overlap(state.len(), index_len, spare) {
        let index = read_index()?;
        return Projection::decode(Encoded {
            state,
            index,
            texts: Vec::new(),
        })
        .ok();
    }
    parallel(state, read_index)
}

fn parallel(
    state: Vec<u8>,
    mut read_index: impl FnMut() -> Option<Vec<u8>> + Send,
) -> Option<Projection> {
    let (state, fetched) = thread::scope(|scope| {
        let reader = thread::Builder::new()
            .name("bead-index".into())
            .spawn_scoped(scope, &mut read_index);
        let state = CachedState::read(state).ok();
        let fetched = reader.map(|worker| worker.join().ok().flatten());
        (state, fetched)
    });
    let index = resolve(fetched, read_index)?;
    state?.with_index(index).ok()
}

fn resolve(
    fetched: io::Result<Option<Vec<u8>>>,
    read_index: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    // Only a failed spawn leaves the file cursor untouched.
    fetched.unwrap_or_else(|_| read_index())
}

#[cfg(test)]
mod tests {
    use super::*;
    use beadroll_core::journal::Journal;
    use beadroll_core::projection::project;

    #[test]
    fn both_sections_and_two_spare_cpus_are_required() {
        let n = MIN_PART;
        assert!(!overlap(n, n as u64, 0));
        assert!(!overlap(n, n as u64, 1));
        assert!(!overlap(n - 1, n as u64, 2));
        assert!(!overlap(n, (n - 1) as u64, 2));
        assert!(overlap(n, n as u64, 2));
        assert!(overlap(usize::MAX, u64::MAX, usize::MAX));
    }

    #[test]
    fn the_caller_only_reads_the_index_if_the_worker_did_not_start() {
        let mut calls = 0;
        let mut read = || {
            calls += 1;
            Some(vec![7])
        };
        let recovered = resolve(Err(io::Error::other("no thread")), &mut read);
        assert_eq!(recovered, Some(vec![7]));
        assert_eq!(resolve(Ok(None), &mut read), None);
        assert_eq!(resolve(Ok(Some(vec![5])), read), Some(vec![5]));
        assert_eq!(calls, 1);
    }

    #[test]
    fn the_parallel_read_joins_before_returning_and_rejects_bad_sections() {
        let projection = project(Journal::new()).unwrap();
        let (encoded, places) = projection.encode(0);
        let mut reader = None;
        let restored = parallel(encoded.state.clone(), || {
            reader = Some(thread::current().id());
            Some(encoded.index.clone())
        })
        .unwrap();
        assert_ne!(reader.unwrap(), thread::current().id());
        let (again, after) = restored.encode(0);
        assert_eq!(again.state, encoded.state);
        assert_eq!(again.index, encoded.index);
        assert_eq!(after, places);
        assert!(parallel(encoded.state.clone(), || None).is_none());
        assert!(parallel(encoded.state, || Some(Vec::new())).is_none());
        let mut calls = 0;
        assert!(
            parallel(Vec::new(), || {
                calls += 1;
                Some(encoded.index.clone())
            })
            .is_none()
        );
        assert_eq!(calls, 1);
    }
}
