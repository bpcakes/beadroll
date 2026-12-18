use std::path::PathBuf;

use beadroll_core::journal::JournalOrder;
use beadroll_core::replay::Group;

use super::{Held, Made, Now, Sources, TextsGeneration, kept, save};
use crate::journal::{ContentSums, load_listed};
use crate::view::ViewError;
use crate::workspace::Workspace;

pub(super) fn rebuild(ws: &Workspace, segments: &[PathBuf], build: &str) -> Result<Now, ViewError> {
    let loaded = load_listed(ws, segments, ContentSums::Compute)?;
    let sources = Sources::read(ws, segments, &loaded);
    let mut projection = beadroll_core::projection::project_with(
        loaded.journal,
        ws.settings.prepare_workers,
        prepare,
    )?;
    let read = (segments.iter().zip(loaded.segments))
        .map(|(path, (key, sum))| kept(ws, path, key, JournalOrder::Sequenced, sum))
        .chain(loaded.attempts.iter().map(|attempt| {
            kept(
                ws,
                &attempt.path,
                attempt.key,
                JournalOrder::Attempt,
                attempt.sum,
            )
        }))
        .collect::<Option<Vec<Held>>>();
    if let Some(files) = read.filter(|_| loaded.whole) {
        let build = build.to_owned();
        let texts = TextsGeneration::ZERO;
        save(
            ws,
            Made {
                build,
                files,
                texts,
            },
            &mut projection,
        );
    }
    Ok(Now::Projection(Box::new(projection), sources))
}

fn prepare(groups: &[Group<'_>]) {
    dispatch(groups.iter().filter(|group| group.has_work()), Group::apply);
}

fn dispatch<'a, T: Sync + 'a>(mut jobs: impl Iterator<Item = &'a T> + Clone, apply: fn(&T)) {
    let Some(caller) = jobs.next() else {
        return;
    };
    let count = jobs.clone().count();
    if count == 0 {
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        return;
    }

    // Tokio can unwind if the OS refuses to create a runtime worker.
    let Ok(Ok(runtime)) = std::panic::catch_unwind(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(count)
            .thread_name("bead-replay")
            .thread_stack_size(8 * 1024 * 1024)
            .build()
    }) else {
        return;
    };
    tokio_scoped::ScopeBuilder::from_runtime(&runtime).scope(|scope| {
        for job in jobs {
            scope.spawn(async move { apply(job) });
        }
        apply(caller);
    });
}

#[cfg(test)]
mod tests {
    use std::{sync::OnceLock, thread};

    use super::dispatch;

    fn record(slot: &OnceLock<thread::Thread>) {
        slot.set(thread::current()).unwrap();
    }

    #[test]
    fn only_nonempty_groups_run_and_the_caller_takes_the_first_one() {
        for width in 2..=8 {
            let slots: Vec<_> = (0..width * 2).map(|_| OnceLock::new()).collect();
            dispatch(slots.iter().skip(1).step_by(2), record);
            let caller = thread::current().id();
            assert_eq!(slots[1].get().unwrap().id(), caller);
            for slot in slots.iter().step_by(2) {
                assert!(slot.get().is_none());
            }
            for slot in slots.iter().skip(3).step_by(2) {
                let worker = slot.get().unwrap();
                assert_ne!(worker.id(), caller);
                assert_eq!(worker.name(), Some("bead-replay"));
            }
        }
    }

    #[test]
    fn a_single_group_is_left_for_the_serial_finish() {
        let slot = OnceLock::new();
        dispatch(std::iter::once(&slot), record);
        assert!(slot.get().is_none());
    }

    #[test]
    fn nested_runtime_contexts_leave_groups_for_the_serial_finish() {
        let slots = [OnceLock::new(), OnceLock::new()];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async { dispatch(slots.iter(), record) });
        assert!(slots.iter().all(|slot| slot.get().is_none()));
    }
}
