use std::path::Path;

use beadroll_core::published::{JournalKind, journal_file};
use beadroll_git::TreeEntry;
use beadroll_store::{EntryPresence, ExactEntryCache, layout};

use crate::error::Error;

pub(super) fn check_listing(events_dir: &Path, listing: &[TreeEntry]) -> Result<(), Error> {
    let mut cache = ExactEntryCache::default();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some((machine, kind)) = journal_file(path) else {
            continue;
        };
        if cache.check(events_dir, machine)? == EntryPresence::Absent {
            continue;
        }
        let machine_dir = events_dir.join(machine);
        match kind {
            JournalKind::Segment => {
                if let Some(file) = path.rsplit('/').next() {
                    let _ = cache.check(&machine_dir, file)?;
                }
            }
            JournalKind::Attempt => {
                if cache.check(&machine_dir, layout::CLAIMS)? == EntryPresence::Present
                    && let Some(file) = path.rsplit('/').next()
                {
                    let _ = cache.check(&machine_dir.join(layout::CLAIMS), file)?;
                }
            }
        }
    }
    Ok(())
}
