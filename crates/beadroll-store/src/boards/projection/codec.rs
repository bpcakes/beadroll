use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use beadroll_core::board::{BOARD_PROJECTION_ENCODING, BoardProjection};
use beadroll_core::projection::{ContentSum, sum};
use rustix::fs::{Mode, OFlags};

use crate::memo::FileKey;

const MAGIC: &[u8; 16] = b"bead board proj\n";
const LAYOUT: u32 = 1;
const HEADER_LEN: usize = 16 + 4 + 4 + 2 * 8 + 2 * 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeldSegment {
    pub(super) rel_path: String,
    pub(super) key: FileKey,
    pub(super) sum: ContentSum,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BoardMade {
    pub(super) build: String,
    pub(super) files: Vec<HeldSegment>,
}

pub(super) struct StoredBoardCache {
    pub(super) made: BoardMade,
    pub(super) written: i128,
    file: File,
    payload_len: u64,
    payload_sum: ContentSum,
}

impl StoredBoardCache {
    pub(super) fn decode_payload(mut self) -> Option<BoardProjection> {
        let payload = read_part(&mut self.file, self.payload_len, self.payload_sum)?;
        BoardProjection::decode(&payload).ok()
    }
}

pub(super) fn read_cache_file(path: &Path) -> Option<StoredBoardCache> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let mut file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len();
    let written = FileKey::of_meta(&meta)?.written();
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    let mut at = Fields(&header, 0);
    let ok = at.take::<16>()? == *MAGIC
        && u32::from_le_bytes(at.take()?) == BOARD_PROJECTION_ENCODING
        && u32::from_le_bytes(at.take()?) == LAYOUT;
    if !ok {
        return None;
    }
    let made_len = at.u64()?;
    let payload_len = at.u64()?;
    let made_sum = ContentSum::from_bytes(at.take()?);
    let payload_sum = ContentSum::from_bytes(at.take()?);
    let expected_size = (HEADER_LEN as u64)
        .checked_add(made_len)?
        .checked_add(payload_len)?;
    if expected_size != size {
        return None;
    }
    let made_bytes = read_part(&mut file, made_len, made_sum)?;
    let made = decode_made(&made_bytes)?;
    Some(StoredBoardCache {
        made,
        written,
        file,
        payload_len,
        payload_sum,
    })
}

pub(super) fn encode_header(made: &[u8], payload: &[u8]) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    out[0..16].copy_from_slice(MAGIC);
    out[16..20].copy_from_slice(&BOARD_PROJECTION_ENCODING.to_le_bytes());
    out[20..24].copy_from_slice(&LAYOUT.to_le_bytes());
    out[24..32].copy_from_slice(&(made.len() as u64).to_le_bytes());
    out[32..40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    out[40..56].copy_from_slice(sum(made).as_bytes());
    out[56..72].copy_from_slice(sum(payload).as_bytes());
    out
}

pub(super) fn encode_made(made: &BoardMade) -> Vec<u8> {
    let mut out = Vec::new();
    let write_text = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    };
    write_text(&mut out, &made.build);
    out.extend_from_slice(&(made.files.len() as u64).to_le_bytes());
    for held in &made.files {
        write_text(&mut out, &held.rel_path);
        out.extend_from_slice(held.sum.as_bytes());
        out.extend_from_slice(&held.key.bytes());
    }
    out
}

fn read_part(file: &mut File, len: u64, expected: ContentSum) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes).ok()?;
    (sum(&bytes) == expected).then_some(bytes)
}

fn decode_made(bytes: &[u8]) -> Option<BoardMade> {
    let mut at = Fields(bytes, 0);
    let build = at.text()?;
    let count = usize::try_from(at.u64()?).ok()?;
    let mut files = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let rel_path = at.text()?;
        let sum = ContentSum::from_bytes(at.take::<16>()?);
        let key = FileKey::from_bytes(at.take()?);
        files.push(HeldSegment { rel_path, key, sum });
    }
    (at.1 == bytes.len()).then_some(BoardMade { build, files })
}

struct Fields<'a>(&'a [u8], usize);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let end = self.1.checked_add(N)?;
        let taken = self.0.get(self.1..end)?.try_into().ok()?;
        self.1 = end;
        Some(taken)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }

    fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.u64()?).ok()?;
        let end = self.1.checked_add(len)?;
        let text = std::str::from_utf8(self.0.get(self.1..end)?)
            .ok()?
            .to_owned();
        self.1 = end;
        Some(text)
    }
}

#[cfg(test)]
pub(in super::super) fn encode_forged_cache_for_test(
    build: &str,
    rel_path: &str,
    key: FileKey,
    sum: ContentSum,
    projection: &BoardProjection,
) -> Vec<u8> {
    let made = BoardMade {
        build: build.to_owned(),
        files: vec![HeldSegment {
            rel_path: rel_path.to_owned(),
            key,
            sum,
        }],
    };
    let made_bytes = encode_made(&made);
    let payload = projection.encode();
    let header = encode_header(&made_bytes, &payload);
    let mut out = Vec::with_capacity(header.len() + made_bytes.len() + payload.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&made_bytes);
    out.extend_from_slice(&payload);
    out
}
