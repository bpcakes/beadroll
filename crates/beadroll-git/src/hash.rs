use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};

use crate::{ObjectFormat, ObjectKind};

pub fn remote_digest(url: &OsStr) -> String {
    format!("sha256:{}", hex(&Sha256::digest(url.as_bytes())))
}

pub fn local_remote_digest(url: &OsStr, resolved: &OsStr) -> String {
    if url == resolved {
        return remote_digest(url);
    }
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    hasher.update([0]);
    hasher.update(resolved.as_bytes());
    format!("sha256:{}", hex(&hasher.finalize()))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(Arc<str>);

impl Oid {
    pub fn parse(hex: &str) -> Option<Self> {
        Self::is_hex(hex.as_bytes()).then(|| Self(hex.into()))
    }

    pub fn from_bytes(hex: &[u8]) -> Option<Self> {
        Self::parse(std::str::from_utf8(hex).ok()?)
    }

    pub fn is_hex(name: &[u8]) -> bool {
        ObjectFormat::from_hex_len(name.len()).is_some()
            && name.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn format(&self) -> ObjectFormat {
        if self.0.len() == ObjectFormat::Sha1.hex_len() {
            ObjectFormat::Sha1
        } else {
            ObjectFormat::Sha256
        }
    }

    pub(crate) fn from_raw(bytes: &[u8], format: ObjectFormat) -> Option<Self> {
        (bytes.len() == format.raw_len()).then(|| Self(hex(bytes).into()))
    }

    pub(crate) fn raw_bytes(&self) -> impl Iterator<Item = u8> {
        let digit = |b: u8| {
            if b.is_ascii_digit() {
                b - b'0'
            } else {
                b - b'a' + 10
            }
        };
        self.0
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(move |[hi, lo]| digit(*hi) * 16 + digit(*lo))
    }
}

impl std::fmt::Display for Oid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<OsStr> for Oid {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

pub struct ObjectHasher(HashState);

enum HashState {
    Sha1 {
        state: [u32; 5],
        block: [u8; 64],
        buffered: usize,
        total_bytes: u64,
    },
    Sha256(Sha256),
}

impl ObjectHasher {
    pub fn new(kind: ObjectKind, size: u64, format: ObjectFormat) -> Self {
        let header = format!("{kind} {size}\0");
        let mut hasher = Self(match format {
            ObjectFormat::Sha1 => HashState::Sha1 {
                state: [
                    0x6745_2301,
                    0xEFCD_AB89,
                    0x98BA_DCFE,
                    0x1032_5476,
                    0xC3D2_E1F0,
                ],
                block: [0; 64],
                buffered: 0,
                total_bytes: 0,
            },
            ObjectFormat::Sha256 => HashState::Sha256(Sha256::new()),
        });
        hasher.update(header.as_bytes());
        hasher
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        match &mut self.0 {
            HashState::Sha1 {
                state,
                block,
                buffered,
                total_bytes,
            } => {
                *total_bytes = total_bytes.wrapping_add(bytes.len() as u64);
                if *buffered > 0 {
                    let take = (64 - *buffered).min(bytes.len());
                    block[*buffered..*buffered + take].copy_from_slice(&bytes[..take]);
                    *buffered += take;
                    bytes = &bytes[take..];
                    if *buffered == 64 {
                        compress(state, block);
                        *buffered = 0;
                    }
                }
                let (chunks, rem) = bytes.as_chunks::<64>();
                for chunk in chunks {
                    compress(state, chunk);
                }
                if !rem.is_empty() {
                    block[..rem.len()].copy_from_slice(rem);
                    *buffered = rem.len();
                }
            }
            HashState::Sha256(hasher) => hasher.update(bytes),
        }
    }

    pub fn finish(self) -> Oid {
        let name = match self.0 {
            HashState::Sha1 {
                mut state,
                mut block,
                mut buffered,
                total_bytes,
            } => {
                let bits = total_bytes.wrapping_mul(8);
                block[buffered] = 0x80;
                buffered += 1;
                if buffered > 56 {
                    block[buffered..].fill(0);
                    compress(&mut state, &block);
                    buffered = 0;
                }
                block[buffered..56].fill(0);
                block[56..64].copy_from_slice(&bits.to_be_bytes());
                compress(&mut state, &block);
                let mut digest = [0u8; 20];
                for (out, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
                    *out = word.to_be_bytes();
                }
                hex(&digest)
            }
            HashState::Sha256(hasher) => hex(&hasher.finalize()),
        };
        Oid(name.into())
    }
}

pub fn object_id(kind: ObjectKind, data: &[u8], format: ObjectFormat) -> Oid {
    let mut hasher = ObjectHasher::new(kind, data.len() as u64, format);
    hasher.update(data);
    hasher.finish()
}

pub(crate) fn hex(raw: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * raw.len());
    for byte in raw {
        for nibble in [byte >> 4, byte & 0xf] {
            out.push(char::from(DIGITS[usize::from(nibble)]));
        }
    }
    out
}

#[cfg(test)]
fn sha1<const N: usize>(parts: [&[u8]; N]) -> [u8; 20] {
    let mut message = parts.concat();
    let bits = (message.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    for block in message.as_chunks::<64>().0 {
        compress(&mut state, block);
    }
    let mut digest = [0u8; 20];
    for (out, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *out = word.to_be_bytes();
    }
    digest
}

fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut schedule = [0u32; 80];
    for (word, bytes) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    for at in 16..80 {
        schedule[at] =
            (schedule[at - 3] ^ schedule[at - 8] ^ schedule[at - 14] ^ schedule[at - 16])
                .rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (at, word) in schedule.iter().enumerate() {
        let (f, k) = match at {
            0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6),
        };
        let next = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(*word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = next;
    }
    for (word, add) in state.iter_mut().zip([a, b, c, d, e]) {
        *word = word.wrapping_add(add);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(
            hex(&sha1([b""])),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex(&sha1([b"abc"])),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            hex(&sha1([long])),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha1([&million[..]])),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
        assert_eq!(sha1([&long[..7], &long[7..]]), sha1([long]));
    }

    #[test]
    fn object_ids_round_trip_only_full_lowercase_names_of_the_right_size() {
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let bytes: Vec<u8> = (0..=u8::MAX).rev().take(format.raw_len()).collect();
            let oid = Oid::from_raw(&bytes, format).unwrap();
            assert_eq!(oid.format(), format);
            assert_eq!(Oid::parse(oid.as_str()), Some(oid.clone()));
            assert_eq!(oid.raw_bytes().collect::<Vec<_>>(), bytes);
            assert!(Oid::from_raw(&bytes[1..], format).is_none());
            assert!(Oid::parse(&oid.as_str()[1..]).is_none());
            assert!(Oid::parse(&oid.as_str().to_uppercase()).is_none());
            assert!(Oid::parse(&"g".repeat(format.hex_len())).is_none());
        }
        assert!(Oid::parse("HEAD").is_none());
    }

    #[test]
    fn object_ids_are_gits() {
        assert_eq!(
            object_id(ObjectKind::Blob, b"hello\n", ObjectFormat::Sha1).as_str(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        assert_eq!(
            object_id(ObjectKind::Blob, b"hello\n", ObjectFormat::Sha256).as_str(),
            "2cf8d83d9ee29543b34a87727421fdecb7e3f3a183d337639025de576db9ebb4"
        );
        assert_eq!(
            object_id(ObjectKind::Tree, b"", ObjectFormat::Sha1).as_str(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(
            object_id(ObjectKind::Tree, b"", ObjectFormat::Sha256).as_str(),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
        assert_eq!(ObjectFormat::from_hex_len(41), None);
    }

    #[test]
    fn streaming_object_hasher_matches_independent_oracles_across_padding_boundaries() {
        for len in 0usize..=200 {
            let data: Vec<u8> = (0u8..=255).cycle().take(len).collect();
            for kind in [
                ObjectKind::Blob,
                ObjectKind::Commit,
                ObjectKind::Tree,
                ObjectKind::Tag,
            ] {
                let header = format!("{kind} {len}\0");
                let expected_sha1 = hex(&sha1([header.as_bytes(), &data]));
                let mut sha256_oracle = Sha256::new();
                sha256_oracle.update(header.as_bytes());
                sha256_oracle.update(&data);
                let expected_sha256 = hex(&sha256_oracle.finalize());

                for (format, expected) in [
                    (ObjectFormat::Sha1, expected_sha1),
                    (ObjectFormat::Sha256, expected_sha256),
                ] {
                    for chunk_size in [1, 7, 63, 64, 65] {
                        let mut hasher = ObjectHasher::new(kind, len as u64, format);
                        for chunk in data.chunks(chunk_size) {
                            hasher.update(chunk);
                        }
                        assert_eq!(hasher.finish().as_str(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn local_remote_digest_distinguishes_same_relative_url_at_different_destinations() {
        let relative = OsStr::new("../upstream.git");
        let a = local_remote_digest(relative, OsStr::new("/a/upstream.git"));
        let b = local_remote_digest(relative, OsStr::new("/b/upstream.git"));
        assert_ne!(a, b);
        assert_ne!(a, remote_digest(relative));
        assert_eq!(
            local_remote_digest(OsStr::new("/a/upstream.git"), OsStr::new("/a/upstream.git")),
            remote_digest(OsStr::new("/a/upstream.git"))
        );
    }
}
