use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use beadroll_core::projection::{ContentSum, ENCODING, Encoded, Projection, TextsGeneration, sum};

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
    index_at: u64,
    index_len: usize,
    index_sum: ContentSum,
}

impl Stored {
    pub(super) fn decode(self, points: &crate::failpoint::Failpoints) -> Option<Projection> {
        Projection::decode(self.encoded(points)?).ok()
    }

    fn encoded(mut self, points: &crate::failpoint::Failpoints) -> Option<Encoded> {
        drop(self.made);
        points.hit("projection.read-index");
        self.file.seek(SeekFrom::Start(self.index_at)).ok()?;
        let mut index = vec![0; self.index_len];
        self.file.read_exact(&mut index).ok()?;
        if sum(&index) != self.index_sum {
            return None;
        }
        Some(Encoded {
            state: self.state,
            index,
            texts: Vec::new(),
        })
    }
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
    let mut parts = vec![0; usize::try_from(index_at).ok()? - HEADER];
    file.read_exact(&mut parts).ok()?;
    let state = parts.split_off(usize::try_from(made_len).ok()?);
    if sum(&parts) != made_sum || sum(&state) != state_sum {
        return None;
    }
    let (flag, sources) = parts.split_last()?;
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
        state,
        file,
        index_at,
        index_len: usize::try_from(index_len).ok()?,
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
