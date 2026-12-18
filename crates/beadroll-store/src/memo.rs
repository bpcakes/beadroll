use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::text::{is_ascii_digits, newlines, parse_ascii_integer};
use beadroll_git::{IoError, Oid};

use crate::boards::{BoardTransportLock, StagedBoardDir};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{read_keyed, read_keyed_regular, write_cache_whole};
use crate::layout;
use crate::workspace::Workspace;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MemoRead {
    #[default]
    Whole,
    Partial,
}

const HEADER: &[u8] = b"bead journal memo 1\n";

pub fn memo_path(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::SYNC_GIT).join(layout::JOURNAL_MEMO)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileKeyParts {
    pub(crate) len: u64,
    pub(crate) modified: i128,
    pub(crate) changed: i128,
    pub(crate) inode: u64,
    pub(crate) device: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileKey {
    len: u64,
    modified: i128,
    changed: i128,
    inode: u64,
    device: u64,
}

impl FileKey {
    pub fn of(path: &Path) -> Option<FileKey> {
        FileKey::of_meta(&std::fs::metadata(path).ok()?)
    }

    pub(crate) fn of_meta(meta: &std::fs::Metadata) -> Option<FileKey> {
        let nanos = |secs: i64, nsecs: i64| i128::from(secs) * 1_000_000_000 + i128::from(nsecs);
        meta.is_file().then(|| FileKey {
            len: meta.len(),
            modified: nanos(meta.mtime(), meta.mtime_nsec()),
            changed: nanos(meta.ctime(), meta.ctime_nsec()),
            inode: meta.ino(),
            device: meta.dev(),
        })
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub fn byte_len(&self) -> u64 {
        self.len
    }

    pub(crate) fn written(&self) -> i128 {
        self.modified
    }

    pub(crate) fn settled_before(&self, moment: i128) -> bool {
        self.modified < moment && self.changed < moment
    }

    pub(crate) fn same_file(&self, other: &FileKey) -> bool {
        self.inode == other.inode && self.device == other.device
    }

    pub(crate) fn up_to(self, len: u64) -> FileKey {
        FileKey { len, ..self }
    }

    #[cfg(test)]
    pub(crate) fn parts(&self) -> FileKeyParts {
        FileKeyParts {
            len: self.len,
            modified: self.modified,
            changed: self.changed,
            inode: self.inode,
            device: self.device,
        }
    }

    pub(crate) const BYTES: usize = 56;

    pub(crate) fn bytes(&self) -> [u8; FileKey::BYTES] {
        let mut out = [0; FileKey::BYTES];
        out[..8].copy_from_slice(&self.len.to_le_bytes());
        out[8..24].copy_from_slice(&self.modified.to_le_bytes());
        out[24..40].copy_from_slice(&self.changed.to_le_bytes());
        out[40..48].copy_from_slice(&self.inode.to_le_bytes());
        out[48..].copy_from_slice(&self.device.to_le_bytes());
        out
    }

    pub(crate) fn from_bytes(bytes: [u8; FileKey::BYTES]) -> FileKey {
        let eight = |at: usize| {
            let mut part = [0; 8];
            part.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(part)
        };
        let sixteen = |at: usize| {
            let mut part = [0; 16];
            part.copy_from_slice(&bytes[at..at + 16]);
            i128::from_le_bytes(part)
        };
        FileKey {
            len: eight(0),
            modified: sixteen(8),
            changed: sixteen(24),
            inode: eight(40),
            device: eight(48),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts(parts: FileKeyParts) -> FileKey {
        FileKey {
            len: parts.len,
            modified: parts.modified,
            changed: parts.changed,
            inode: parts.inode,
            device: parts.device,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Remembered {
    key: FileKey,
    lines: Option<usize>,
    blob: Option<Oid>,
}

#[derive(Clone, Debug, Default)]
pub struct Memo {
    files: BTreeMap<String, Remembered>,
    changed: bool,
    partial: MemoRead,
}

impl Memo {
    pub fn load(ws: &Workspace) -> Memo {
        Memo::load_of(ws, &|_| true, MemoRead::Whole)
    }

    pub fn load_only(ws: &Workspace, wanted: &dyn Fn(&str) -> bool) -> Memo {
        Memo::load_of(ws, wanted, MemoRead::Partial)
    }

    fn load_of(ws: &Workspace, wanted: &dyn Fn(&str) -> bool, partial: MemoRead) -> Memo {
        let (data, key) = read_keyed_regular(&memo_path(ws)).unwrap_or_default();
        let mut files = parse(&data, wanted).unwrap_or_default();
        settled(&mut files, key.map(|memo| memo.written()));
        Memo {
            files,
            changed: false,
            partial,
        }
    }

    fn known(&self, path: &str, key: &FileKey) -> Option<&Remembered> {
        self.files.get(path).filter(|file| file.key == *key)
    }

    pub fn blob(&self, path: &str, key: &FileKey) -> Option<&Oid> {
        self.known(path, key)?.blob.as_ref()
    }

    fn known_lines(&self, path: &str, key: &FileKey) -> Option<usize> {
        self.known(path, key)?.lines
    }

    pub fn lines(&mut self, path: &str, file: &Path) -> Result<usize, Error> {
        if let Some(key) = FileKey::of(file)
            && let Some(lines) = self.known_lines(path, &key)
        {
            return Ok(lines);
        }
        let (data, key) = read_keyed(file).map_err(|e| IoError::at(&e, file))?;
        let lines = newlines(&data);
        if let Some(key) = key {
            let blob = self.blob(path, &key).cloned();
            self.set(path, key, Some(lines), blob);
        }
        Ok(lines)
    }

    pub fn hashed(&mut self, path: &str, key: FileKey, blob: &Oid) {
        let lines = self.known_lines(path, &key);
        self.set(path, key, lines, Some(blob.to_owned()));
    }

    pub fn wrote(&mut self, path: &str, file: &Path, data: &[u8], blob: Option<&Oid>) {
        if let Some(key) = FileKey::of(file) {
            self.set(path, key, Some(newlines(data)), blob.cloned());
        }
    }

    pub fn forget_blobs(&mut self) {
        for file in self.files.values_mut() {
            self.changed |= file.blob.take().is_some();
        }
    }

    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        let before = self.files.len();
        self.files.retain(|path, _| keep(path));
        self.changed |= self.files.len() != before;
    }

    pub fn save(&mut self, ws: &Workspace) {
        if ws.is_board() {
            return;
        }
        self.save_in_sync_git(&ws.dir.join(layout::SYNC_GIT), &ws.settings.failpoints);
    }

    pub fn save_board(&mut self, transport: &BoardTransportLock<'_>) {
        self.save_in_sync_git(
            &transport.store().sync_git_dir(),
            &transport.store().workspace().settings.failpoints,
        );
    }

    pub fn save_staged(&mut self, staged: &StagedBoardDir, failpoints: &Failpoints) {
        self.save_in_sync_git(&staged.sync_git_dir(), failpoints);
    }

    fn save_in_sync_git(&mut self, sync_git: &Path, failpoints: &Failpoints) {
        if !self.changed || self.partial == MemoRead::Partial || !sync_git.is_dir() {
            return;
        }
        if write_cache_whole(
            &sync_git.join(layout::JOURNAL_MEMO),
            &self.render(),
            failpoints,
        )
        .is_ok()
        {
            self.changed = false;
        }
    }

    fn set(&mut self, path: &str, key: FileKey, lines: Option<usize>, blob: Option<Oid>) {
        let file = Remembered { key, lines, blob };
        if self.files.get(path) != Some(&file) {
            self.files.insert(path.to_owned(), file);
            self.changed = true;
        }
    }

    fn render(&self) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        for (path, file) in &self.files {
            let FileKey {
                len,
                modified,
                changed,
                inode,
                device,
            } = file.key;
            let lines = file.lines.map_or_else(|| "-".to_owned(), |n| n.to_string());
            let blob = file.blob.as_ref().map_or("-", Oid::as_str);
            out.extend_from_slice(path.as_bytes());
            out.push(0);
            out.extend_from_slice(
                format!("{len} {modified} {changed} {inode} {device} {lines} {blob}\n").as_bytes(),
            );
        }
        out
    }
}

fn settled(files: &mut BTreeMap<String, Remembered>, written: Option<i128>) {
    match written {
        Some(written) => files.retain(|_, file| file.key.settled_before(written)),
        None => files.clear(),
    }
}

fn parse(data: &[u8], wanted: &dyn Fn(&str) -> bool) -> Option<BTreeMap<String, Remembered>> {
    let mut rest = std::str::from_utf8(data.strip_prefix(HEADER)?).ok()?;
    let mut files = BTreeMap::new();
    let mut last: Option<&str> = None;
    while !rest.is_empty() {
        let nul = rest.find('\0')?;
        let path = rest.get(..nul)?;
        if path.is_empty() || last.is_some_and(|last| path <= last) {
            return None;
        }
        last = Some(path);
        let after = rest.get(nul + 1..)?;
        let end = after.find('\n')?;
        let fields = after.get(..end)?;
        if wanted(path) {
            files.insert(path.to_owned(), fields_of(fields)?);
        } else if !fields_are_written(fields) {
            return None;
        }
        rest = after.get(end + 1..)?;
    }
    Some(files)
}

fn split_fields(fields: &str) -> Option<[&str; 7]> {
    let mut words = fields.split(' ');
    let mut parts = [""; 7];
    for part in &mut parts {
        *part = words.next()?;
    }
    words.next().is_none().then_some(parts)
}

fn fields_of(fields: &str) -> Option<Remembered> {
    let [len, modified, changed, inode, device, lines, blob] = split_fields(fields)?;
    let key = FileKey {
        len: parse_ascii_integer(len)?,
        modified: parse_ascii_integer(modified)?,
        changed: parse_ascii_integer(changed)?,
        inode: parse_ascii_integer(inode)?,
        device: parse_ascii_integer(device)?,
    };
    let lines = match lines {
        "-" => None,
        lines => Some(parse_ascii_integer(lines)?),
    };
    let blob = match blob {
        "-" => None,
        name => Some(Oid::parse(name)?),
    };
    Some(Remembered { key, lines, blob })
}

fn fields_are_written(fields: &str) -> bool {
    let Some([len, modified, changed, inode, device, lines, blob]) = split_fields(fields) else {
        return false;
    };
    number_is_written::<u64>(len, 19)
        && number_is_written::<i128>(modified, 38)
        && number_is_written::<i128>(changed, 38)
        && number_is_written::<u64>(inode, 19)
        && number_is_written::<u64>(device, 19)
        && (lines == "-" || number_is_written::<usize>(lines, 9))
        && (blob == "-" || Oid::is_hex(blob.as_bytes()))
}

fn number_is_written<N: std::str::FromStr>(text: &str, safe: usize) -> bool {
    let plain = text.len() <= safe && is_ascii_digits(text);
    plain || parse_ascii_integer::<N>(text).is_some()
}

#[cfg(test)]
mod tests;
