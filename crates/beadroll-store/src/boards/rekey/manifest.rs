use std::path::Path;

use beadroll_core::board::OldSegmentTruncate;
use beadroll_core::id::ReplicaId;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::published::is_segment_file;

use super::super::io::{encode_u64, read_regular_json, require_str, require_u64};
use crate::error::Error;

pub(super) const REKEY_MANIFEST_FILE: &str = "manifest.json";
pub(super) const REKEY_SEGMENTS_DIR: &str = "segments";
pub(super) const REKEY_QUARANTINE_DIR: &str = "quarantine";
pub(super) const MAX_REKEY_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const REKEY_MANIFEST_VERSION: i64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RekeyClearUncertain {
    Keep,
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RekeyManifest {
    pub(super) old_replica: ReplicaId,
    pub(super) new_replica: ReplicaId,
    pub(super) binding_epoch: u64,
    pub(super) archive_stamp: String,
    pub(super) clear_uncertain_push: RekeyClearUncertain,
    pub(super) segments: Vec<String>,
    pub(super) quarantine: Vec<String>,
    pub(super) truncate_old: Vec<OldSegmentTruncate>,
    pub(super) remove_old: Vec<String>,
}

pub(super) fn is_valid_quarantine_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != "."
        && name != ".."
        && name.contains(".fork-")
}

fn is_valid_archive_stamp(stamp: &str) -> bool {
    let digits = stamp.strip_prefix('-').unwrap_or(stamp);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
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
        if !is_valid_archive_stamp(&self.archive_stamp) {
            return Err(Error::Config(format!(
                "{}: invalid rekey archive_stamp {:?}",
                path.display(),
                self.archive_stamp
            )));
        }
        for seg in &self.segments {
            if !is_segment_file(seg) {
                return Err(Error::Config(format!(
                    "{}: invalid staged segment name {seg:?}",
                    path.display()
                )));
            }
        }
        for q in &self.quarantine {
            if !is_valid_quarantine_name(q) {
                return Err(Error::Config(format!(
                    "{}: invalid staged quarantine name {q:?}",
                    path.display()
                )));
            }
        }
        for trunc in &self.truncate_old {
            if !is_segment_file(&trunc.file) || trunc.keep_len > trunc.orig_len {
                return Err(Error::Config(format!(
                    "{}: invalid truncate_old entry {:?}",
                    path.display(),
                    trunc.file
                )));
            }
        }
        for rem in &self.remove_old {
            if !is_segment_file(rem) {
                return Err(Error::Config(format!(
                    "{}: invalid remove_old segment name {rem:?}",
                    path.display()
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
            "archive_stamp".to_owned(),
            Value::from(self.archive_stamp.as_str()),
        );
        obj.insert(
            "clear_uncertain_push".to_owned(),
            Value::Bool(self.clear_uncertain_push == RekeyClearUncertain::Clear),
        );
        obj.insert("segments".to_owned(), Value::from(self.segments.clone()));
        obj.insert(
            "quarantine".to_owned(),
            Value::from(self.quarantine.clone()),
        );
        let trunc_values: Vec<Value> = self
            .truncate_old
            .iter()
            .map(|entry| {
                let mut item = Object::new();
                item.insert("file".to_owned(), Value::from(entry.file.as_str()));
                item.insert("keep_len".to_owned(), encode_u64(entry.keep_len));
                item.insert("orig_len".to_owned(), encode_u64(entry.orig_len));
                Value::from(item)
            })
            .collect();
        obj.insert("truncate_old".to_owned(), Value::Array(trunc_values));
        obj.insert(
            "remove_old".to_owned(),
            Value::from(self.remove_old.clone()),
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

    pub(super) fn read(stage_dir: &Path) -> Result<Self, Error> {
        let path = stage_dir.join(REKEY_MANIFEST_FILE);
        let Some(obj) = read_regular_json(&path, MAX_REKEY_MANIFEST_BYTES)? else {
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
        let archive_stamp = require_str(&obj, "archive_stamp", &path)?.to_owned();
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
        let segments = require_str_array(&obj, "segments", &path)?;
        let quarantine = require_str_array(&obj, "quarantine", &path)?;
        let truncate_old = require_truncate_array(&obj, &path)?;
        let remove_old = require_str_array(&obj, "remove_old", &path)?;
        let manifest = Self {
            old_replica,
            new_replica,
            binding_epoch,
            archive_stamp,
            clear_uncertain_push,
            segments,
            quarantine,
            truncate_old,
            remove_old,
        };
        manifest.validate(&path)?;
        Ok(manifest)
    }
}

fn require_str_array(obj: &Object, key: &str, path: &Path) -> Result<Vec<String>, Error> {
    let items = obj
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Config(format!("{}: missing or invalid `{key}`", path.display())))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str().ok_or_else(|| {
            Error::Config(format!(
                "{}: `{key}` entries must be strings",
                path.display()
            ))
        })?;
        out.push(text.to_owned());
    }
    Ok(out)
}

fn require_truncate_array(obj: &Object, path: &Path) -> Result<Vec<OldSegmentTruncate>, Error> {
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
        let file = require_str(entry, "file", path)?.to_owned();
        let keep_len = require_u64(entry, "keep_len", path)?;
        let orig_len = require_u64(entry, "orig_len", path)?;
        out.push(OldSegmentTruncate {
            file,
            keep_len,
            orig_len,
        });
    }
    Ok(out)
}
