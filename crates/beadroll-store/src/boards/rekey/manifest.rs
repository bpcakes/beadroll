mod validate;

use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use sha2::{Digest as _, Sha256};

use super::super::io::{
    encode_u64, read_regular_json_at, require_replica, require_str, require_u64,
};
use crate::error::Error;

pub(super) const REKEY_MANIFEST_FILE: &str = "manifest.json";
pub(super) const REKEY_SEGMENTS_DIR: &str = "segments";
pub(super) const REKEY_OLD_SEGMENTS_DIR: &str = "old_segments";
pub(super) const REKEY_QUARANTINE_DIR: &str = "quarantine";
pub(super) const MAX_REKEY_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_NAME_BYTES: usize = 255;
const REKEY_MANIFEST_VERSION: i64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RekeyClearUncertain {
    Keep,
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StagedFileDigest {
    pub(super) file: String,
    pub(super) len: u64,
    pub(super) sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InstallOldSpec {
    pub(super) file: String,
    pub(super) len: u64,
    pub(super) sha256: String,
    pub(super) prior_len: Option<u64>,
    pub(super) prior_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TruncateOldSpec {
    pub(super) file: String,
    pub(super) archive_name: String,
    pub(super) keep_len: u64,
    pub(super) orig_len: u64,
    pub(super) keep_sha256: String,
    pub(super) archive_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RemoveOldSpec {
    pub(super) file: String,
    pub(super) archive_name: String,
    pub(super) orig_len: u64,
    pub(super) archive_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RekeyManifest {
    pub(super) old_replica: ReplicaId,
    pub(super) new_replica: ReplicaId,
    pub(super) binding_epoch: u64,
    pub(super) clear_uncertain_push: RekeyClearUncertain,
    pub(super) segments: Vec<StagedFileDigest>,
    pub(super) install_old: Vec<InstallOldSpec>,
    pub(super) quarantine: Vec<StagedFileDigest>,
    pub(super) truncate_old: Vec<TruncateOldSpec>,
    pub(super) remove_old: Vec<RemoveOldSpec>,
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from(b"0123456789abcdef"[(byte >> 4) as usize]));
        out.push(char::from(b"0123456789abcdef"[(byte & 0x0f) as usize]));
    }
    out
}

pub(super) fn is_valid_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn is_valid_archive_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ARCHIVE_NAME_BYTES
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != "."
        && name != ".."
        && name.contains(".fork-")
}

impl RekeyManifest {
    pub(super) fn serialize(&self, path: &Path) -> Result<String, Error> {
        self.validate(path)?;
        let obj = Fields::new()
            .with("version", REKEY_MANIFEST_VERSION)
            .with("old_replica", self.old_replica.as_str())
            .with("new_replica", self.new_replica.as_str())
            .with("binding_epoch", encode_u64(self.binding_epoch))
            .with(
                "clear_uncertain_push",
                self.clear_uncertain_push == RekeyClearUncertain::Clear,
            )
            .with(
                "segments",
                encode_entries(&self.segments, encode_file_digest),
            )
            .with(
                "install_old",
                encode_entries(&self.install_old, encode_install_old),
            )
            .with(
                "quarantine",
                encode_entries(&self.quarantine, encode_file_digest),
            )
            .with(
                "truncate_old",
                encode_entries(&self.truncate_old, encode_truncate),
            )
            .with(
                "remove_old",
                encode_entries(&self.remove_old, encode_remove),
            );
        let text = json::write(&obj.into_value(), Format::INDENTED)?;
        if text.len() as u64 > MAX_REKEY_MANIFEST_BYTES {
            return Err(Error::Config(format!(
                "{} exceeds maximum size of {MAX_REKEY_MANIFEST_BYTES} bytes",
                path.display()
            )));
        }
        Ok(text)
    }

    pub(super) fn read_at(stage_fd: &OwnedFd, stage_dir: &Path) -> Result<Self, Error> {
        let path = stage_dir.join(REKEY_MANIFEST_FILE);
        let Some(obj) = read_regular_json_at(
            stage_fd,
            stage_dir,
            REKEY_MANIFEST_FILE,
            MAX_REKEY_MANIFEST_BYTES,
        )?
        else {
            return Err(Error::Config(format!(
                "missing rekey manifest {}",
                path.display()
            )));
        };
        let version = obj
            .get("version")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::Config(format!("{}: missing `version`", path.display())))?;
        if version != REKEY_MANIFEST_VERSION {
            return Err(Error::Config(format!(
                "{}: unsupported rekey manifest version {version}",
                path.display()
            )));
        }
        let old_replica = require_replica(&obj, "old_replica", &path)?;
        let new_replica = require_replica(&obj, "new_replica", &path)?;
        let binding_epoch = require_u64(&obj, "binding_epoch", &path)?;
        let clear_uncertain_push = match obj.get("clear_uncertain_push") {
            Some(Value::Bool(true)) => RekeyClearUncertain::Clear,
            Some(Value::Bool(false)) => RekeyClearUncertain::Keep,
            _ => {
                return Err(Error::Config(format!(
                    "{}: missing or invalid `clear_uncertain_push`",
                    path.display()
                )));
            }
        };
        let manifest = Self {
            old_replica,
            new_replica,
            binding_epoch,
            clear_uncertain_push,
            segments: require_entries(&obj, "segments", &path, decode_file_digest)?,
            install_old: if obj.contains_key("install_old") {
                require_entries(&obj, "install_old", &path, decode_install_old)?
            } else {
                Vec::new()
            },
            quarantine: require_entries(&obj, "quarantine", &path, decode_file_digest)?,
            truncate_old: require_entries(&obj, "truncate_old", &path, decode_truncate)?,
            remove_old: require_entries(&obj, "remove_old", &path, decode_remove)?,
        };
        manifest.validate(&path)?;
        Ok(manifest)
    }
}

fn encode_entries<T>(items: &[T], encode: fn(&T) -> Fields) -> Value {
    Value::Array(items.iter().map(|item| encode(item).into_value()).collect())
}

fn digest_fields(file: &str, len: u64, sha256: &str) -> Fields {
    Fields::new()
        .with("file", file)
        .with("len", encode_u64(len))
        .with("sha256", sha256)
}

fn encode_file_digest(item: &StagedFileDigest) -> Fields {
    digest_fields(&item.file, item.len, &item.sha256)
}

fn encode_install_old(item: &InstallOldSpec) -> Fields {
    digest_fields(&item.file, item.len, &item.sha256)
        .with_some("prior_len", item.prior_len.map(encode_u64))
        .with_some("prior_sha256", item.prior_sha256.as_deref())
}

fn encode_truncate(item: &TruncateOldSpec) -> Fields {
    Fields::new()
        .with("file", item.file.as_str())
        .with("archive_name", item.archive_name.as_str())
        .with("keep_len", encode_u64(item.keep_len))
        .with("orig_len", encode_u64(item.orig_len))
        .with("keep_sha256", item.keep_sha256.as_str())
        .with("archive_sha256", item.archive_sha256.as_str())
}

fn encode_remove(item: &RemoveOldSpec) -> Fields {
    Fields::new()
        .with("file", item.file.as_str())
        .with("archive_name", item.archive_name.as_str())
        .with("orig_len", encode_u64(item.orig_len))
        .with("archive_sha256", item.archive_sha256.as_str())
}

fn require_entries<T>(
    obj: &Object,
    key: &str,
    path: &Path,
    decode: fn(&Object, &Path) -> Result<T, Error>,
) -> Result<Vec<T>, Error> {
    let items = obj
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Config(format!("{}: missing or invalid `{key}`", path.display())))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let entry = item.as_object().ok_or_else(|| {
            Error::Config(format!(
                "{}: `{key}` entries must be objects",
                path.display()
            ))
        })?;
        out.push(decode(entry, path)?);
    }
    Ok(out)
}

fn decode_file_digest(entry: &Object, path: &Path) -> Result<StagedFileDigest, Error> {
    Ok(StagedFileDigest {
        file: require_str(entry, "file", path)?.to_owned(),
        len: require_u64(entry, "len", path)?,
        sha256: require_str(entry, "sha256", path)?.to_owned(),
    })
}

fn decode_install_old(entry: &Object, path: &Path) -> Result<InstallOldSpec, Error> {
    let digest = decode_file_digest(entry, path)?;
    let (prior_len, prior_sha256) =
        if entry.contains_key("prior_len") || entry.contains_key("prior_sha256") {
            (
                Some(require_u64(entry, "prior_len", path)?),
                Some(require_str(entry, "prior_sha256", path)?.to_owned()),
            )
        } else {
            (None, None)
        };
    Ok(InstallOldSpec {
        file: digest.file,
        len: digest.len,
        sha256: digest.sha256,
        prior_len,
        prior_sha256,
    })
}

fn decode_truncate(entry: &Object, path: &Path) -> Result<TruncateOldSpec, Error> {
    Ok(TruncateOldSpec {
        file: require_str(entry, "file", path)?.to_owned(),
        archive_name: require_str(entry, "archive_name", path)?.to_owned(),
        keep_len: require_u64(entry, "keep_len", path)?,
        orig_len: require_u64(entry, "orig_len", path)?,
        keep_sha256: require_str(entry, "keep_sha256", path)?.to_owned(),
        archive_sha256: require_str(entry, "archive_sha256", path)?.to_owned(),
    })
}

fn decode_remove(entry: &Object, path: &Path) -> Result<RemoveOldSpec, Error> {
    Ok(RemoveOldSpec {
        file: require_str(entry, "file", path)?.to_owned(),
        archive_name: require_str(entry, "archive_name", path)?.to_owned(),
        orig_len: require_u64(entry, "orig_len", path)?,
        archive_sha256: require_str(entry, "archive_sha256", path)?.to_owned(),
    })
}
