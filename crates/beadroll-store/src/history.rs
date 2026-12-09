use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_core::history::{self as entries, HistoryEntry};
use beadroll_core::order::causal_order;
use beadroll_core::projection::ContentSum;

use crate::{
    Error, FileKey, Workspace,
    fs::{abandoned, content_sum, read_keyed, write_cache_parts},
    journal::{ContentSums, Loaded, claim_files_afresh, load_listed, segment_files},
    layout,
};

const MAGIC: &[u8] = b"bead history 3\n";

pub fn history(ws: &Workspace) -> Result<Vec<HistoryEntry>, Error> {
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    let path = ws.dir.join(layout::HISTORY);
    if let Some(rows) = cached(ws, &path, &segments) {
        return Ok(rows);
    }
    let mut loaded = load_listed(ws, &segments, ContentSums::Skip)?;
    let journal = loaded.journal.settled_view();
    let (order, _) = causal_order(journal);
    let rows: Vec<_> = order
        .iter()
        .filter_map(|id| journal.event(*id))
        .map(HistoryEntry::from)
        .collect();
    if ws.dir.is_dir()
        && loaded.whole
        && let Some(stamp) = loaded_stamp(ws, &segments, &loaded)
    {
        let bytes = entries::cached(&rows);
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(stamp.as_bytes());
        header.extend_from_slice(content_sum(&bytes).as_bytes());
        abandoned::remove(&[&path]);
        let _ = write_cache_parts(&path, &[&header, &bytes], &ws.settings.failpoints);
    }
    Ok(rows)
}

fn cached(
    ws: &Workspace,
    path: &Path,
    segments: &[std::path::PathBuf],
) -> Option<Vec<HistoryEntry>> {
    let (bytes, file) = read_keyed(path).ok()?;
    let mut stamp = Stamp::new(ws)?;
    let written = file?.written();
    for path in segments {
        stamp.settled(path, FileKey::of(path)?, written)?;
    }
    let (attempts, _) = claim_files_afresh(ws).ok()?;
    for path in attempts.iter() {
        stamp.settled(path, FileKey::of(path)?, written)?;
    }
    let bytes = bytes.strip_prefix(MAGIC)?;
    let saved = ContentSum::from_bytes(bytes.get(..16)?.try_into().ok()?);
    let sum = ContentSum::from_bytes(bytes.get(16..32)?.try_into().ok()?);
    let data = bytes.get(32..)?;
    if saved != stamp.finish() || sum != content_sum(data) {
        return None;
    }
    entries::from_cached(data)
}

#[cfg(test)]
mod tests;

fn loaded_stamp(
    ws: &Workspace,
    segments: &[std::path::PathBuf],
    loaded: &Loaded,
) -> Option<ContentSum> {
    let mut stamp = Stamp::new(ws)?;
    for (path, (key, _)) in segments.iter().zip(&loaded.segments) {
        stamp.add(path, (*key)?);
    }
    for attempt in &loaded.attempts {
        stamp.add(&attempt.path, attempt.key?);
    }
    Some(stamp.finish())
}

struct Stamp(Vec<u8>);

impl Stamp {
    fn new(ws: &Workspace) -> Option<Self> {
        let mut stamp = Self(Vec::new());
        stamp.bytes(ws.settings.build.as_deref()?.as_bytes());
        Some(stamp)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0
            .extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.0.extend_from_slice(bytes);
    }

    fn add(&mut self, path: &Path, key: FileKey) {
        self.bytes(path.as_os_str().as_bytes());
        self.0.extend_from_slice(&key.bytes());
    }

    fn settled(&mut self, path: &Path, key: FileKey, written: i128) -> Option<()> {
        if !key.settled_before(written) {
            return None;
        }
        self.add(path, key);
        Some(())
    }

    fn finish(self) -> ContentSum {
        content_sum(&self.0)
    }
}
