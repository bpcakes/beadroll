use std::os::fd::OwnedFd;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::published::is_segment_file;
use sha2::{Digest as _, Sha256};

use super::super::io::{encode_u64, read_regular_json_at, require_str, require_u64};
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
    pub(super) fn validate(&self, path: &Path) -> Result<(), Error> {
        if self.old_replica == self.new_replica {
            return Err(Error::Config(format!(
                "{}: rekey old_replica and new_replica must differ",
                path.display()
            )));
        }
        if self.binding_epoch == 0 {
            return Err(Error::Config(format!(
                "{}: rekey binding_epoch must be at least 1",
                path.display()
            )));
        }
        for seg in &self.segments {
            if !is_segment_file(&seg.file)
                || seg.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_sha256_hex(&seg.sha256)
            {
                return Err(Error::Config(format!(
                    "{}: invalid staged segment entry {:?}",
                    path.display(),
                    seg.file
                )));
            }
        }
        for seg in &self.install_old {
            let prior_valid = match (seg.prior_len, seg.prior_sha256.as_deref()) {
                (None, None) => true,
                (Some(_), Some(sha)) => is_valid_sha256_hex(sha),
                _ => false,
            };
            if !is_segment_file(&seg.file)
                || seg.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_sha256_hex(&seg.sha256)
                || !prior_valid
            {
                return Err(Error::Config(format!(
                    "{}: invalid staged old-replica segment entry {:?}",
                    path.display(),
                    seg.file
                )));
            }
        }
        for q in &self.quarantine {
            if !is_valid_archive_name(&q.file) || !is_valid_sha256_hex(&q.sha256) {
                return Err(Error::Config(format!(
                    "{}: invalid staged quarantine entry {:?}",
                    path.display(),
                    q.file
                )));
            }
        }
        for trunc in &self.truncate_old {
            if !is_segment_file(&trunc.file)
                || !is_valid_archive_name(&trunc.archive_name)
                || trunc.keep_len >= trunc.orig_len
                || !is_valid_sha256_hex(&trunc.keep_sha256)
                || !is_valid_sha256_hex(&trunc.archive_sha256)
            {
                return Err(Error::Config(format!(
                    "{}: invalid truncate_old entry {:?}",
                    path.display(),
                    trunc.file
                )));
            }
        }
        for rem in &self.remove_old {
            if !is_segment_file(&rem.file)
                || !is_valid_archive_name(&rem.archive_name)
                || !is_valid_sha256_hex(&rem.archive_sha256)
            {
                return Err(Error::Config(format!(
                    "{}: invalid remove_old entry {:?}",
                    path.display(),
                    rem.file
                )));
            }
        }
        Ok(())
    }

    pub(super) fn serialize(&self, path: &Path) -> Result<String, Error> {
        self.validate(path)?;
        let mut obj = Object::new();
        obj.insert("version".to_owned(), Value::from(REKEY_MANIFEST_VERSION));
        obj.insert(
            "old_replica".to_owned(),
            Value::from(self.old_replica.as_str()),
        );
        obj.insert(
            "new_replica".to_owned(),
            Value::from(self.new_replica.as_str()),
        );
        obj.insert("binding_epoch".to_owned(), encode_u64(self.binding_epoch));
        obj.insert(
            "clear_uncertain_push".to_owned(),
            Value::Bool(self.clear_uncertain_push == RekeyClearUncertain::Clear),
        );
        obj.insert(
            "segments".to_owned(),
            Value::Array(self.segments.iter().map(encode_file_digest).collect()),
        );
        obj.insert(
            "install_old".to_owned(),
            Value::Array(self.install_old.iter().map(encode_install_old).collect()),
        );
        obj.insert(
            "quarantine".to_owned(),
            Value::Array(self.quarantine.iter().map(encode_file_digest).collect()),
        );
        obj.insert(
            "truncate_old".to_owned(),
            Value::Array(
                self.truncate_old
                    .iter()
                    .map(|entry| {
                        let mut item = Object::new();
                        item.insert("file".to_owned(), Value::from(entry.file.as_str()));
                        item.insert(
                            "archive_name".to_owned(),
                            Value::from(entry.archive_name.as_str()),
                        );
                        item.insert("keep_len".to_owned(), encode_u64(entry.keep_len));
                        item.insert("orig_len".to_owned(), encode_u64(entry.orig_len));
                        item.insert(
                            "keep_sha256".to_owned(),
                            Value::from(entry.keep_sha256.as_str()),
                        );
                        item.insert(
                            "archive_sha256".to_owned(),
                            Value::from(entry.archive_sha256.as_str()),
                        );
                        Value::from(item)
                    })
                    .collect(),
            ),
        );
        obj.insert(
            "remove_old".to_owned(),
            Value::Array(
                self.remove_old
                    .iter()
                    .map(|entry| {
                        let mut item = Object::new();
                        item.insert("file".to_owned(), Value::from(entry.file.as_str()));
                        item.insert(
                            "archive_name".to_owned(),
                            Value::from(entry.archive_name.as_str()),
                        );
                        item.insert("orig_len".to_owned(), encode_u64(entry.orig_len));
                        item.insert(
                            "archive_sha256".to_owned(),
                            Value::from(entry.archive_sha256.as_str()),
                        );
                        Value::from(item)
                    })
                    .collect(),
            ),
        );
        let text = json::write(&Value::from(obj), Format::INDENTED)?;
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
        let old_raw = require_str(&obj, "old_replica", &path)?;
        let old_replica = ReplicaId::parse(old_raw).ok_or_else(|| {
            Error::Config(format!(
                "{}: invalid old_replica {old_raw:?}",
                path.display()
            ))
        })?;
        let new_raw = require_str(&obj, "new_replica", &path)?;
        let new_replica = ReplicaId::parse(new_raw).ok_or_else(|| {
            Error::Config(format!(
                "{}: invalid new_replica {new_raw:?}",
                path.display()
            ))
        })?;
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
        let segments = require_digest_array(&obj, "segments", &path)?;
        let install_old = if obj.contains_key("install_old") {
            require_install_old_array(&obj, &path)?
        } else {
            Vec::new()
        };
        let quarantine = require_digest_array(&obj, "quarantine", &path)?;
        let truncate_old = require_truncate_array(&obj, &path)?;
        let remove_old = require_remove_array(&obj, &path)?;
        let manifest = Self {
            old_replica,
            new_replica,
            binding_epoch,
            clear_uncertain_push,
            segments,
            install_old,
            quarantine,
            truncate_old,
            remove_old,
        };
        manifest.validate(&path)?;
        Ok(manifest)
    }
}

fn encode_file_digest(item: &StagedFileDigest) -> Value {
    let mut obj = Object::new();
    obj.insert("file".to_owned(), Value::from(item.file.as_str()));
    obj.insert("len".to_owned(), encode_u64(item.len));
    obj.insert("sha256".to_owned(), Value::from(item.sha256.as_str()));
    Value::from(obj)
}

fn encode_install_old(item: &InstallOldSpec) -> Value {
    let mut obj = Object::new();
    obj.insert("file".to_owned(), Value::from(item.file.as_str()));
    obj.insert("len".to_owned(), encode_u64(item.len));
    obj.insert("sha256".to_owned(), Value::from(item.sha256.as_str()));
    if let (Some(plen), Some(psha)) = (item.prior_len, item.prior_sha256.as_deref()) {
        obj.insert("prior_len".to_owned(), encode_u64(plen));
        obj.insert("prior_sha256".to_owned(), Value::from(psha));
    }
    Value::from(obj)
}

fn require_install_old_array(obj: &Object, path: &Path) -> Result<Vec<InstallOldSpec>, Error> {
    let items = obj
        .get("install_old")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::Config(format!(
                "{}: missing or invalid `install_old`",
                path.display()
            ))
        })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let entry = item.as_object().ok_or_else(|| {
            Error::Config(format!(
                "{}: `install_old` entries must be objects",
                path.display()
            ))
        })?;
        let file = require_str(entry, "file", path)?.to_owned();
        let len = require_u64(entry, "len", path)?;
        let sha256 = require_str(entry, "sha256", path)?.to_owned();
        let has_plen = entry.contains_key("prior_len");
        let has_psha = entry.contains_key("prior_sha256");
        let (prior_len, prior_sha256) = if has_plen || has_psha {
            (
                Some(require_u64(entry, "prior_len", path)?),
                Some(require_str(entry, "prior_sha256", path)?.to_owned()),
            )
        } else {
            (None, None)
        };
        out.push(InstallOldSpec {
            file,
            len,
            sha256,
            prior_len,
            prior_sha256,
        });
    }
    Ok(out)
}

fn require_digest_array(
    obj: &Object,
    key: &str,
    path: &Path,
) -> Result<Vec<StagedFileDigest>, Error> {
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
        let file = require_str(entry, "file", path)?.to_owned();
        let len = require_u64(entry, "len", path)?;
        let sha256 = require_str(entry, "sha256", path)?.to_owned();
        out.push(StagedFileDigest { file, len, sha256 });
    }
    Ok(out)
}

fn require_truncate_array(obj: &Object, path: &Path) -> Result<Vec<TruncateOldSpec>, Error> {
    let items = obj
        .get("truncate_old")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::Config(format!(
                "{}: missing or invalid `truncate_old`",
                path.display()
            ))
        })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let entry = item.as_object().ok_or_else(|| {
            Error::Config(format!(
                "{}: `truncate_old` entries must be objects",
                path.display()
            ))
        })?;
        out.push(TruncateOldSpec {
            file: require_str(entry, "file", path)?.to_owned(),
            archive_name: require_str(entry, "archive_name", path)?.to_owned(),
            keep_len: require_u64(entry, "keep_len", path)?,
            orig_len: require_u64(entry, "orig_len", path)?,
            keep_sha256: require_str(entry, "keep_sha256", path)?.to_owned(),
            archive_sha256: require_str(entry, "archive_sha256", path)?.to_owned(),
        });
    }
    Ok(out)
}

fn require_remove_array(obj: &Object, path: &Path) -> Result<Vec<RemoveOldSpec>, Error> {
    let items = obj
        .get("remove_old")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::Config(format!(
                "{}: missing or invalid `remove_old`",
                path.display()
            ))
        })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let entry = item.as_object().ok_or_else(|| {
            Error::Config(format!(
                "{}: `remove_old` entries must be objects",
                path.display()
            ))
        })?;
        out.push(RemoveOldSpec {
            file: require_str(entry, "file", path)?.to_owned(),
            archive_name: require_str(entry, "archive_name", path)?.to_owned(),
            orig_len: require_u64(entry, "orig_len", path)?,
            archive_sha256: require_str(entry, "archive_sha256", path)?.to_owned(),
        });
    }
    Ok(out)
}
