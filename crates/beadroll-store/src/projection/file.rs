use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;

use beadroll_core::projection::{ContentSum, ENCODING, Encoded, Projection, TextsGeneration};

use crate::memo::FileKey;
use beadroll_core::journal::JournalOrder;

const MAGIC: &[u8; 16] = b"bead projection\n";

const LAYOUT: u32 = 3;

const HEADER: usize = 16 + 4 + 4 + 3 * 8 + 3 * 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Held {
    pub(super) path: String,
    pub(super) key: FileKey,
    pub(super) kind: JournalOrder,
    pub(super) sum: Option<ContentSum>,
}

impl Held {
    pub(super) fn is_segment(&self) -> bool {
        self.kind == JournalOrder::Sequenced
    }

    pub(super) fn with_sum(self, sum: Option<ContentSum>) -> Held {
        Held { sum, ..self }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Made {
    pub(super) build: String,
    pub(super) files: Vec<Held>,
    pub(super) texts: TextsGeneration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CatchUp {
    Verify,
    Extend,
}

impl CatchUp {
    pub(super) fn of(projection: &Projection) -> Self {
        if projection.extendable() {
            Self::Extend
        } else {
            Self::Verify
        }
    }
}

pub(super) struct Stored {
    pub(super) made: Made,
    pub(super) catch_up: CatchUp,
    pub(super) written: i128,
    pub(super) size: u64,
    pub(super) state: Vec<u8>,
    file: File,
    index_len: u64,
    index_sum: ContentSum,
}

impl Stored {
    pub(super) fn decode(self, points: &crate::failpoint::Failpoints) -> Option<Projection> {
        Projection::decode(self.encoded(points)?).ok()
    }

    fn encoded(mut self, points: &crate::failpoint::Failpoints) -> Option<Encoded> {
        drop(self.made);
        points.hit("projection.read-index");
        let index = read_part(&mut self.file, self.index_len, self.index_sum)?;
        Some(Encoded {
            state: self.state,
            index,
            texts: Vec::new(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SumMode {
    Serial,
    Parallel,
}

fn parallel_mode() -> SumMode {
    static MODE: OnceLock<SumMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        if thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
            SumMode::Parallel
        } else {
            SumMode::Serial
        }
    })
}

fn sum(bytes: &[u8]) -> ContentSum {
    const PARALLEL_BYTES: usize = 1024 * 1024;
    if bytes.len() < PARALLEL_BYTES {
        return beadroll_core::projection::sum(bytes);
    }
    sum_in(bytes, parallel_mode())
}

fn sum_in(bytes: &[u8], mode: SumMode) -> ContentSum {
    match mode {
        SumMode::Serial => beadroll_core::projection::sum(bytes),
        SumMode::Parallel => parallel_sum(bytes),
    }
}

fn parallel_sum(bytes: &[u8]) -> ContentSum {
    let [first, second] = ContentSum::passes(bytes);
    thread::scope(|scope| {
        let job = thread::Builder::new().spawn_scoped(scope, first);
        let high = second();
        let low = finish_pass(job, first);
        ContentSum::from_passes(low, high)
    })
}

fn finish_pass(
    job: std::io::Result<thread::ScopedJoinHandle<'_, u64>>,
    fallback: impl FnOnce() -> u64,
) -> u64 {
    job.ok()
        .and_then(|job| job.join().ok())
        .unwrap_or_else(fallback)
}

fn read_part(file: &mut File, len: u64, expected: ContentSum) -> Option<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(len).ok()?];
    file.read_exact(&mut bytes).ok()?;
    (sum(&bytes) == expected).then_some(bytes)
}

pub(super) fn read(path: &Path) -> Option<Stored> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let (size, written) = (meta.len(), FileKey::of_meta(&meta)?.written());
    let mut header = [0u8; HEADER];
    file.read_exact(&mut header).ok()?;
    let mut at = Fields(&header, 0);
    let ok = at.take::<16>()? == *MAGIC
        && u32::from_le_bytes(at.take()?) == ENCODING
        && u32::from_le_bytes(at.take()?) == LAYOUT;
    if !ok {
        return None;
    }
    let (made_len, state_len, index_len) = (at.number()?, at.number()?, at.number()?);
    let [made_sum, state_sum, index_sum] = [
        ContentSum::from_bytes(at.take()?),
        ContentSum::from_bytes(at.take()?),
        ContentSum::from_bytes(at.take()?),
    ];
    let index_at = (HEADER as u64)
        .checked_add(made_len)?
        .checked_add(state_len)?;
    if index_at.checked_add(index_len)? != size {
        return None;
    }
    let metadata = read_part(&mut file, made_len, made_sum)?;
    let (flag, sources) = metadata.split_last()?;
    let catch_up = match flag {
        0 => CatchUp::Verify,
        1 => CatchUp::Extend,
        _ => return None,
    };
    Some(Stored {
        made: unmade(sources)?,
        catch_up,
        written,
        size,
        state: read_part(&mut file, state_len, state_sum)?,
        file,
        index_len,
        index_sum,
    })
}

impl Made {
    pub(super) fn journal_bytes(&self) -> u64 {
        self.files.iter().map(|held| held.key.len()).sum()
    }
}

pub(super) fn head(made: &Made, encoded: &Encoded, catch_up: CatchUp) -> Vec<u8> {
    let mut made = made_bytes(made);
    made.push(u8::from(catch_up == CatchUp::Extend));
    let mut out = Vec::with_capacity(HEADER + made.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&ENCODING.to_le_bytes());
    out.extend_from_slice(&LAYOUT.to_le_bytes());
    for part in [&made, &encoded.state, &encoded.index] {
        out.extend_from_slice(&(part.len() as u64).to_le_bytes());
    }
    for part in [&made, &encoded.state, &encoded.index] {
        out.extend_from_slice(sum(part).as_bytes());
    }
    out.extend_from_slice(&made);
    out
}

pub(super) fn parts<'a>(head: &'a [u8], encoded: &'a Encoded) -> [&'a [u8]; 3] {
    [head, &encoded.state, &encoded.index]
}

fn made_bytes(made: &Made) -> Vec<u8> {
    let mut out = Vec::new();
    let text = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    };
    text(&mut out, &made.build);
    out.extend_from_slice(&(made.files.len() as u64).to_le_bytes());
    for held in &made.files {
        text(&mut out, &held.path);
        out.push(u8::from(held.kind == JournalOrder::Sequenced));
        match held.sum {
            Some(sum) => {
                out.push(1);
                out.extend_from_slice(sum.as_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&held.key.bytes());
    }
    out.extend_from_slice(made.texts.as_bytes());
    out
}

fn unmade(bytes: &[u8]) -> Option<Made> {
    let mut at = Fields(bytes, 0);
    let build = at.text()?;
    let count = usize::try_from(at.number()?).ok()?;
    let mut files = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let path = at.text()?;
        let kind = match at.take::<1>()? {
            [0] => JournalOrder::Attempt,
            [1] => JournalOrder::Sequenced,
            _ => return None,
        };
        let sum = match at.take::<1>()? {
            [0] => None,
            [1] => Some(ContentSum::from_bytes(at.take::<16>()?)),
            _ => return None,
        };
        let key = FileKey::from_bytes(at.take()?);
        files.push(Held {
            path,
            key,
            kind,
            sum,
        });
    }
    let texts = TextsGeneration::from_bytes(at.take::<16>()?);
    (at.1 == bytes.len()).then_some(Made {
        build,
        files,
        texts,
    })
}

struct Fields<'a>(&'a [u8], usize);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let end = self.1.checked_add(N)?;
        let taken = self.0.get(self.1..end)?.try_into().ok()?;
        self.1 = end;
        Some(taken)
    }

    fn number(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }

    fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.number()?).ok()?;
        let end = self.1.checked_add(len)?;
        let text = std::str::from_utf8(self.0.get(self.1..end)?)
            .ok()?
            .to_owned();
        self.1 = end;
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek as _, SeekFrom, Write as _};

    use super::*;

    #[test]
    fn large_parts_use_the_same_checksum_and_reject_a_changed_byte_in_either_half()
    -> std::io::Result<()> {
        let bytes: Vec<_> = (0..=255).cycle().take(2 * 1024 * 1024 + 1).collect();
        for n in [
            0,
            1,
            1024 * 1024 - 1,
            1024 * 1024,
            1024 * 1024 + 1,
            bytes.len(),
        ] {
            let reference = ContentSum::of(&bytes[..n]);
            assert_eq!(sum(&bytes[..n]), reference);
            assert_eq!(sum_in(&bytes[..n], SumMode::Serial), reference);
            assert_eq!(sum_in(&bytes[..n], SumMode::Parallel), reference);
        }

        let expected = ContentSum::of(&bytes);
        let len = bytes.len() as u64;
        let mut file = tempfile::tempfile()?;
        file.write_all(&bytes)?;
        file.seek(SeekFrom::Start(0))?;
        assert_eq!(read_part(&mut file, len, expected), Some(bytes.clone()));

        for at in [0, 7, 8, 15] {
            let mut changed = expected.into_bytes();
            changed[at] ^= 1;
            file.seek(SeekFrom::Start(0))?;
            assert_eq!(
                read_part(&mut file, len, ContentSum::from_bytes(changed)),
                None
            );
        }

        for at in [1234, 1024 * 1024 + 1234] {
            file.seek(SeekFrom::Start(at as u64))?;
            file.write_all(&[bytes[at] ^ 1])?;
            file.seek(SeekFrom::Start(0))?;
            assert_eq!(read_part(&mut file, len, expected), None);
            file.seek(SeekFrom::Start(at as u64))?;
            file.write_all(&[bytes[at]])?;
        }
        Ok(())
    }

    #[test]
    fn parallel_checksum_recovers_from_failed_worker_start_and_join() {
        let bytes: Vec<_> = (0..=255).cycle().take(1024 * 1024 + 17).collect();
        let expected = ContentSum::of(&bytes);
        let [first, second] = ContentSum::passes(&bytes);

        let high = second();
        let low = finish_pass(Err(std::io::Error::other("worker start failed")), first);
        assert_eq!(ContentSum::from_passes(low, high), expected);

        let recovered = thread::scope(|scope| {
            let failed = thread::Builder::new().spawn_scoped(scope, || -> u64 {
                std::panic::resume_unwind(Box::new(()));
            });
            assert!(failed.is_ok());
            let high = second();
            let low = finish_pass(failed, first);
            ContentSum::from_passes(low, high)
        });
        assert_eq!(recovered, expected);
    }
}
