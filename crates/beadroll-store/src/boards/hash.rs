use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use beadroll_git::{IoError, ObjectFormat, Oid};
use rustix::fs::{Mode, OFlags};
use sha2::{Digest as _, Sha256};

use crate::error::Error;

const CHUNK_BYTES: usize = 65_536;

struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 20];
        for (idx, word) in self.state.iter().enumerate() {
            out[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (idx, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[idx] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

enum BlobHasher {
    Sha1(Sha1),
    Sha256(Sha256),
}

impl BlobHasher {
    fn new(format: ObjectFormat, len: u64) -> Self {
        let header = format!("blob {len}\0");
        match format {
            ObjectFormat::Sha1 => {
                let mut hasher = Sha1::new();
                hasher.update(header.as_bytes());
                Self::Sha1(hasher)
            }
            ObjectFormat::Sha256 => {
                let mut hasher = Sha256::new();
                hasher.update(header.as_bytes());
                Self::Sha256(hasher)
            }
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(data),
            Self::Sha256(hasher) => hasher.update(data),
        }
    }

    fn finish(self) -> Result<Oid, Error> {
        let hex = match self {
            Self::Sha1(hasher) => encode_hex(&hasher.finalize()),
            Self::Sha256(hasher) => encode_hex(&hasher.finalize()),
        };
        Oid::parse(&hex)
            .ok_or_else(|| Error::io_message("internal blob digest was not a valid oid"))
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn git_blob_oid(format: ObjectFormat, data: &[u8]) -> Result<Oid, Error> {
    let mut hasher = BlobHasher::new(format, data.len() as u64);
    hasher.update(data);
    hasher.finish()
}

pub fn git_blob_oid_of_path(format: ObjectFormat, path: &Path) -> Result<(u64, Oid), Error> {
    let mut file = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    let meta = file.metadata().map_err(|err| IoError::at(&err, path))?;
    if !meta.file_type().is_file() {
        return Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "board segment is not a regular file",
            ),
            path,
        )
        .into());
    }
    let len = meta.len();
    let oid = git_blob_oid_from_file(format, &mut file, path, len)?;
    Ok((len, oid))
}

pub(crate) fn git_blob_oid_from_file(
    format: ObjectFormat,
    file: &mut File,
    path: &Path,
    len: u64,
) -> Result<Oid, Error> {
    file.seek(SeekFrom::Start(0))
        .map_err(|err| IoError::at(&err, path))?;
    let mut hasher = BlobHasher::new(format, len);
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let read = loop {
            match file.read(&mut buf[..want]) {
                Ok(n) => break n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(IoError::at(&err, path).into()),
            }
        };
        if read == 0 {
            return Err(IoError::at(&io::Error::from(io::ErrorKind::UnexpectedEof), path).into());
        }
        hasher.update(&buf[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0u8; 1];
    let trailing = loop {
        match file.read(&mut extra) {
            Ok(n) => break n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(IoError::at(&err, path).into()),
        }
    };
    if trailing != 0 {
        return Err(IoError::at(
            &io::Error::new(io::ErrorKind::InvalidData, "file grew during hashing"),
            path,
        )
        .into());
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use beadroll_git::Env;

    use super::*;

    #[test]
    fn git_blob_oid_matches_git_hash_object_for_sha1_and_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let payloads: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"a".to_vec(),
            b"{\"v\":2}\n".to_vec(),
            vec![b'x'; 55],
            vec![b'x'; 56],
            vec![b'x'; 63],
            vec![b'x'; 64],
            vec![b'x'; 65],
            vec![b'z'; CHUNK_BYTES * 2 + 19],
        ];
        for (format, flag) in [
            (ObjectFormat::Sha1, "sha1"),
            (ObjectFormat::Sha256, "sha256"),
        ] {
            let repo = dir.path().join(flag);
            std::fs::create_dir_all(&repo).unwrap();
            let env = Env::new(
                [
                    (
                        OsString::from("PATH"),
                        std::env::var_os("PATH").unwrap_or_default(),
                    ),
                    (OsString::from("HOME"), dir.path().as_os_str().to_owned()),
                    (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
                ],
                Some(repo.clone()),
                dir.path().to_path_buf(),
            )
            .unwrap();
            env.git(["init", "-q", "--bare", &format!("--object-format={flag}")])
                .check()
                .unwrap();
            let repo_env = Env::new(
                [
                    (
                        OsString::from("PATH"),
                        std::env::var_os("PATH").unwrap_or_default(),
                    ),
                    (OsString::from("GIT_DIR"), repo.as_os_str().to_owned()),
                ],
                Some(PathBuf::from("/")),
                dir.path().to_path_buf(),
            )
            .unwrap();
            for (idx, payload) in payloads.iter().enumerate() {
                let file_path = dir.path().join(format!("{flag}-{idx}.bin"));
                std::fs::write(&file_path, payload).unwrap();
                let expected = repo_env
                    .git(["hash-object", file_path.to_str().unwrap()])
                    .check()
                    .unwrap()
                    .stdout_text();
                let got_mem = git_blob_oid(format, payload).unwrap();
                assert_eq!(got_mem.as_str(), expected, "{flag} payload {idx}");
                let mut f = File::open(&file_path).unwrap();
                let got_file =
                    git_blob_oid_from_file(format, &mut f, &file_path, payload.len() as u64)
                        .unwrap();
                assert_eq!(got_file, got_mem, "{flag} stream {idx}");
            }
        }
    }
}
