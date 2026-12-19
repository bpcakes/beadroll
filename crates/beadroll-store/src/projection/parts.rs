use std::fs::File;
use std::io::Read as _;

use beadroll_core::projection::ContentSum;

pub(crate) fn read_part(
    file: &mut File,
    len: u64,
    expected: ContentSum,
    sum: impl FnOnce(&[u8]) -> ContentSum,
) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes).ok()?;
    (sum(&bytes) == expected).then_some(bytes)
}

pub(crate) fn write_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u64).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

pub(crate) struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub(crate) fn header(
        bytes: &'a [u8],
        magic: &[u8; 16],
        encoding: u32,
        layout: u32,
    ) -> Option<Self> {
        let mut fields = Self::new(bytes);
        (fields.take::<16>()? == *magic
            && u32::from_le_bytes(fields.take()?) == encoding
            && u32::from_le_bytes(fields.take()?) == layout)
            .then_some(fields)
    }

    pub(crate) fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*taken)
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }

    pub(crate) fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.u64()?).ok()?;
        let (bytes, rest) = self.0.split_at_checked(len)?;
        let text = std::str::from_utf8(bytes).ok()?.to_owned();
        self.0 = rest;
        Some(text)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
