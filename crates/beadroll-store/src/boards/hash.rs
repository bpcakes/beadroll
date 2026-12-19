use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use beadroll_git::{IoError, ObjectFormat, ObjectHasher, ObjectKind, Oid, object_id};
use rustix::fs::{Mode, OFlags};

use crate::error::Error;

const CHUNK_BYTES: usize = 65_536;

pub fn git_blob_oid(format: ObjectFormat, data: &[u8]) -> Result<Oid, Error> {
    Ok(object_id(ObjectKind::Blob, data, format))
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
    let mut hasher = ObjectHasher::new(ObjectKind::Blob, len, format);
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
    Ok(hasher.finish())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use beadroll_git::Env;

    use super::*;

    #[test]
    fn streaming_blob_id_requires_the_exact_file_length() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"payload").unwrap();
        let path = file.path().to_owned();
        for len in [6, 8] {
            let err = git_blob_oid_from_file(ObjectFormat::Sha1, file.as_file_mut(), &path, len)
                .unwrap_err();
            assert!(err.to_string().contains(&path.display().to_string()));
        }
    }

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
