use std::collections::HashSet;
use std::path::{Path, PathBuf};

use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{IoError, Oid, TreeEntry};
use beadroll_store::{Failpoints, PreparedAtomic, complete_prefix, layout, prepare_atomic};

use super::{Merging, newlines};
use crate::Error;

const WIDTH: usize = 8;
const BUFFER_BYTES: usize = 4 * 1024 * 1024;

struct Download {
    path: String,
    target: PathBuf,
    data: Vec<u8>,
    blob: Option<Oid>,
    order: JournalOrder,
    count: usize,
}

impl Merging<'_, '_, '_, '_> {
    pub(super) fn can_bootstrap(&self, listing: &[TreeEntry]) -> bool {
        independent_targets(&self.link.ws.events_dir, listing)
    }

    pub(super) fn bootstrap(&mut self, tip: &Oid, listing: &[TreeEntry]) -> Result<i64, Error> {
        let mut pulled = 0;
        let mut listing = listing.iter().peekable();
        while listing.peek().is_some() {
            let mut downloads = Vec::new();
            let mut bytes = 0;
            while downloads.len() < WIDTH && bytes < BUFFER_BYTES {
                let Some(entry) = listing.next() else {
                    break;
                };
                let Ok(path) = std::str::from_utf8(&entry.path) else {
                    continue;
                };
                let Some(parsed) = JournalPath::canonical(path) else {
                    continue;
                };
                let order = parsed.kind;
                let sha = &entry.oid;
                let blob = self.link.blob(tip, sha)?;
                let (data, written) = if order == JournalOrder::Attempt {
                    (blob, Some(sha.clone()))
                } else {
                    let data = complete_prefix(&blob);
                    let written = (data == blob).then(|| sha.clone());
                    (data, written)
                };
                bytes += data.len();
                downloads.push(Download {
                    path: path.to_owned(),
                    target: self.link.ws.dir.join(path),
                    blob: written,
                    count: if order == JournalOrder::Attempt {
                        1
                    } else {
                        newlines(&data)
                    },
                    data,
                    order,
                });
            }
            let prepared = prepare(&downloads, &self.link.ws.settings.failpoints);
            for (download, prepared) in downloads.iter().zip(prepared) {
                self.facts
                    .remote_counts
                    .insert(download.path.clone(), download.count);
                if let Some(prepared) = prepared? {
                    self.before_writing();
                    prepared.install_unflushed(
                        &mut self.unflushed,
                        &self.link.ws.settings.failpoints,
                    )?;
                    self.wrote(
                        &download.path,
                        &download.target,
                        &download.data,
                        download.blob.as_ref(),
                    );
                    if download.order == JournalOrder::Attempt {
                        self.link.ws.forget_claims(&download.target);
                    }
                    pulled += download.count as i64;
                }
            }
        }
        Ok(pulled)
    }
}

fn independent_targets(events: &Path, listing: &[TreeEntry]) -> bool {
    if !unaliased_directory(events) {
        return false;
    }
    let mut paths = HashSet::new();
    listing.iter().all(|entry| {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            return true;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            return true;
        };
        let folder = events.join(parsed.replica.as_str());
        let target = match parsed.kind {
            JournalOrder::Sequenced => folder.join(parsed.file),
            JournalOrder::Attempt => folder.join(layout::CLAIMS).join(parsed.file),
        };
        paths.insert(path)
            && unaliased_directory(&folder)
            && (parsed.kind != JournalOrder::Attempt
                || unaliased_directory(&folder.join(layout::CLAIMS)))
            && matches!(std::fs::symlink_metadata(target), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    })
}

fn unaliased_directory(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata.is_dir(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn prepare(
    downloads: &[Download],
    failpoints: &Failpoints,
) -> Vec<Result<Option<PreparedAtomic>, Error>> {
    std::thread::scope(|scope| {
        let workers: Vec<_> = downloads
            .iter()
            .map(|download| {
                let worker = std::thread::Builder::new()
                    .name("bead-download".to_owned())
                    .spawn_scoped(scope, move || {
                        if download.order == JournalOrder::Sequenced && download.data.is_empty() {
                            Ok(None)
                        } else {
                            prepare_atomic(&download.target, &download.data, failpoints).map(Some)
                        }
                    });
                (&download.target, worker)
            })
            .collect();
        workers
            .into_iter()
            .map(|(target, worker)| worker_outcome(target, worker))
            .collect()
    })
}

fn worker_outcome<T>(
    target: &Path,
    worker: std::io::Result<std::thread::ScopedJoinHandle<'_, Result<T, beadroll_store::Error>>>,
) -> Result<T, Error> {
    match worker {
        Ok(worker) => worker
            .join()
            .unwrap_or_else(|_| {
                Err(beadroll_store::Error::io_message(
                    "journal preparation worker failed",
                ))
            })
            .map_err(Error::from),
        Err(error) => Err(Error::io_context(
            "cannot start journal preparation",
            IoError::at(&error, target),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_download_requires_distinct_destinations_without_existing_aliases() {
        let sandbox = beadroll_test_support::Sandbox::new(beadroll_test_support::built_bead());
        let events = sandbox.root().join("events");
        let listing = |machine: &str| {
            vec![TreeEntry {
                mode: beadroll_git::REGULAR_BLOB,
                path: format!("events/{machine}/000001.jsonl").into_bytes(),
                oid: Oid::parse(&"a".repeat(40)).unwrap(),
            }]
        };
        let canonical = listing("0000ab01");
        assert!(independent_targets(&events, &canonical));
        let duplicate = [canonical.clone(), canonical.clone()].concat();
        assert!(!independent_targets(&events, &duplicate));
        for machine in [".", "..", "0000AB01", "arbitrary-name"] {
            assert!(!JournalPath::is_canonical_segment(&format!(
                "events/{machine}/000001.jsonl"
            )));
            assert!(!JournalPath::is_canonical_attempt(&format!(
                "events/{machine}/claims/abc.json"
            )));
            assert!(independent_targets(&events, &listing(machine)));
        }
        std::fs::create_dir(&events).unwrap();
        assert!(independent_targets(&events, &canonical));
        let machine = events.join("0000ab01");
        std::os::unix::fs::symlink(sandbox.root().join("absent"), &machine).unwrap();
        assert!(!independent_targets(&events, &canonical));
        std::fs::remove_file(&machine).unwrap();
        std::fs::create_dir(&machine).unwrap();
        assert!(independent_targets(&events, &canonical));
        let file = machine.join("000001.jsonl");
        std::fs::write(&file, b"existing").unwrap();
        assert!(!independent_targets(&events, &canonical));
        std::fs::remove_file(file).unwrap();
        let claim = vec![TreeEntry {
            mode: beadroll_git::REGULAR_BLOB,
            path: b"events/0000ab01/claims/abc.json".to_vec(),
            oid: Oid::parse(&"a".repeat(40)).unwrap(),
        }];
        std::os::unix::fs::symlink(sandbox.root().join("absent"), machine.join("claims")).unwrap();
        assert!(!independent_targets(&events, &claim));
        std::fs::remove_file(machine.join("claims")).unwrap();
        std::fs::remove_dir(machine).unwrap();
        std::fs::remove_dir(&events).unwrap();
        std::os::unix::fs::symlink(sandbox.root().join("absent"), &events).unwrap();
        assert!(!independent_targets(&events, &canonical));
    }

    #[test]
    fn worker_spawn_failure_preserves_os_error_and_raw_target_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let target = Path::new(OsStr::from_bytes(
            b"/store/\xff/events/0000ab01/000001.jsonl",
        ));
        let raw = std::io::Error::from_raw_os_error(13);
        let expected = beadroll_git::strerror(&raw);
        let err = worker_outcome::<()>(target, Err(raw)).unwrap_err();
        assert_eq!(err.os_error(), Some(expected.as_str()));
        let Error::IoContext { context, source } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(*context, "cannot start journal preparation");
        assert_eq!(source.errno, Some(13));
        assert_eq!(source.strerror, expected);
        assert_eq!(source.path.as_deref(), Some(target));
        let shown = err.to_string();
        assert!(
            shown.starts_with(&format!("cannot start journal preparation: {expected}: ")),
            "{shown}"
        );
        assert!(!shown.contains("os error"), "{shown}");
    }
}
