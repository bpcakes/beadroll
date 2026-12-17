use std::fmt;

use sha2::{Digest as _, Sha256};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest128([u8; 16]);

impl Digest128 {
    pub const ZERO: Self = Self([0; 16]);

    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub const fn into_bytes(self) -> [u8; 16] {
        self.0
    }

    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 32 {
            return None;
        }
        let mut out = [0u8; 16];
        let (pairs, _) = bytes.as_chunks::<2>();
        for (slot, pair) in out.iter_mut().zip(pairs) {
            let hi = hex_nibble(pair[0])?;
            let lo = hex_nibble(pair[1])?;
            *slot = (hi << 4) | lo;
        }
        Some(Self(out))
    }

    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(32);
        for byte in self.0 {
            let hi = b"0123456789abcdef"[(byte >> 4) as usize];
            let lo = b"0123456789abcdef"[(byte & 0x0f) as usize];
            out.push(char::from(hi));
            out.push(char::from(lo));
        }
        out
    }
}

impl fmt::Display for Digest128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StandInFlag {
    Normal,
    StandIn,
}

impl StandInFlag {
    const fn as_byte(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::StandIn => 1,
        }
    }
}

pub(crate) fn normal_content_digest(raw_line: &[u8]) -> [u8; 32] {
    Sha256::digest(raw_line).into()
}

pub(crate) fn stand_in_content_digest(variants: &[&[u8]]) -> [u8; 32] {
    let mut sorted: Vec<&[u8]> = variants.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hasher = Sha256::new();
    for variant in sorted {
        hasher.update((variant.len() as u64).to_be_bytes());
        hasher.update(variant);
    }
    hasher.finalize().into()
}

pub(crate) fn compute_ancestry_digest(
    content_digest: &[u8; 32],
    sorted_dep_digests: &[Digest128],
    stand_in: StandInFlag,
) -> Digest128 {
    let mut hasher = Sha256::new();
    hasher.update(content_digest);
    hasher.update((sorted_dep_digests.len() as u64).to_be_bytes());
    for dep in sorted_dep_digests {
        hasher.update(dep.as_bytes());
    }
    hasher.update([stand_in.as_byte()]);
    let full = hasher.finalize();
    let mut truncated = [0u8; 16];
    truncated.copy_from_slice(&full[..16]);
    Digest128(truncated)
}
