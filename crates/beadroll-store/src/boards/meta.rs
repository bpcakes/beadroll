use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::board::{is_valid_board_ref, is_valid_board_workspace};
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_git::Oid;

use super::binding::BoardBinding;
use super::io::{
    MAX_BOARD_META_BYTES, PreparedBoardFile, encode_u64, has_control, optional_str,
    read_regular_json, regular_file_exists, remove_existing_atomic, require_str, require_u64,
    write_existing_atomic,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::layout;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPin {
    pub endpoint: String,
    pub ssh_command: Option<String>,
    pub ref_name: String,
    pub workspace: String,
}

impl PublishedPin {
    pub fn from_binding(binding: &BoardBinding) -> Self {
        Self {
            endpoint: binding.endpoint.clone(),
            ssh_command: binding.ssh_command.clone(),
            ref_name: binding.ref_name.clone(),
            workspace: binding.workspace.clone(),
        }
    }

    fn validate(&self, path: Option<&Path>) -> Result<(), Error> {
        let prefix = |msg: &str| match path {
            Some(path) => Error::Config(format!("{}: {msg}", path.display())),
            None => Error::Config(msg.to_owned()),
        };
        if self.endpoint.is_empty() || has_control(&self.endpoint) {
            return Err(prefix(
                "published pin endpoint must be non-empty without control characters",
            ));
        }
        if let Some(cmd) = &self.ssh_command
            && (cmd.is_empty() || has_control(cmd))
        {
            return Err(prefix(
                "published pin ssh_command must be non-empty without control characters",
            ));
        }
        if !is_valid_board_ref(&self.ref_name) {
            return Err(prefix("published pin ref_name is invalid"));
        }
        if !is_valid_board_workspace(&self.workspace) {
            return Err(prefix("published pin workspace is invalid"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentDigest {
    pub len: u64,
    pub oid: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedState {
    pub pin: PublishedPin,
    pub segments: BTreeMap<String, SegmentDigest>,
}

impl PublishedState {
    pub fn empty_for(binding: &BoardBinding) -> Self {
        Self {
            pin: PublishedPin::from_binding(binding),
            segments: BTreeMap::new(),
        }
    }

    pub fn matches_binding(&self, binding: &BoardBinding) -> bool {
        self.pin == PublishedPin::from_binding(binding)
    }

    fn to_value(&self) -> Result<Value, Error> {
        self.pin.validate(None)?;
        let mut segments = Fields::new();
        for (rel_path, digest) in &self.segments {
            let entry = Fields::new()
                .with("len", encode_u64(digest.len))
                .with("oid", digest.oid.as_str());
            segments.set(rel_path, entry);
        }
        Ok(Fields::new()
            .with("endpoint", self.pin.endpoint.as_str())
            .with("ssh_command", self.pin.ssh_command.as_deref())
            .with("ref_name", self.pin.ref_name.as_str())
            .with("workspace", self.pin.workspace.as_str())
            .with("segments", segments)
            .into_value())
    }

    fn from_object(obj: &Object, path: &Path) -> Result<Self, Error> {
        let pin = PublishedPin {
            endpoint: require_str(obj, "endpoint", path)?.to_owned(),
            ssh_command: optional_str(obj, "ssh_command", path)?,
            ref_name: require_str(obj, "ref_name", path)?.to_owned(),
            workspace: require_str(obj, "workspace", path)?.to_owned(),
        };
        pin.validate(Some(path))?;
        let Some(Value::Object(segs_obj)) = obj.get("segments") else {
            return Err(Error::Config(format!(
                "{}: missing or invalid `segments` object",
                path.display()
            )));
        };
        let mut segments = BTreeMap::new();
        for (rel_path, val) in segs_obj.iter() {
            let Value::Object(entry) = val else {
                return Err(Error::Config(format!(
                    "{}: segment entry {rel_path:?} must be an object",
                    path.display()
                )));
            };
            let len = require_u64(entry, "len", path)?;
            let oid_raw = require_str(entry, "oid", path)?;
            let oid = Oid::parse(oid_raw).ok_or_else(|| {
                Error::Config(format!(
                    "{}: invalid oid {oid_raw:?} for {rel_path:?}",
                    path.display()
                ))
            })?;
            segments.insert(rel_path.clone(), SegmentDigest { len, oid });
        }
        Ok(Self { pin, segments })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardMeta {
    pub last_sync: Option<String>,
    pub published_state: Option<PublishedState>,
}

impl BoardMeta {
    pub(super) fn published_for(&self, binding: &BoardBinding) -> Option<&PublishedState> {
        self.published_state
            .as_ref()
            .filter(|state| state.matches_binding(binding))
    }

    pub fn read(store_dir: &Path) -> Result<Self, Error> {
        let path = store_dir.join(layout::META);
        let Some(obj) = read_regular_json(&path, MAX_BOARD_META_BYTES)? else {
            return Ok(Self::default());
        };
        let last_sync = optional_str(&obj, "last_sync", &path)?;
        let published_state = match obj.get("published_state") {
            None | Some(Value::Null) => None,
            Some(Value::Object(ps)) => Some(PublishedState::from_object(ps, &path)?),
            Some(_) => {
                return Err(Error::Config(format!(
                    "{}: `published_state` must be an object or null",
                    path.display()
                )));
            }
        };
        Ok(Self {
            last_sync,
            published_state,
        })
    }

    pub(super) fn prepare_existing(
        &self,
        store_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<PreparedBoardFile, Error> {
        let published = self
            .published_state
            .as_ref()
            .map(PublishedState::to_value)
            .transpose()?;
        let obj = Fields::new()
            .with("last_sync", self.last_sync.as_deref())
            .with("published_state", published);
        let text = json::write(&obj.into_value(), Format::COMPACT)?;
        PreparedBoardFile::prepare(
            store_dir,
            layout::META,
            text.as_bytes(),
            MAX_BOARD_META_BYTES,
            failpoints,
        )
    }

    pub(super) fn write_existing(
        &self,
        store_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<(), Error> {
        let prepared = self.prepare_existing(store_dir, failpoints)?;
        let committed = prepared.commit_rename(failpoints)?;
        committed.flush(failpoints)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncertainPush {
    pub binding_epoch: u64,
    pub endpoint: String,
    pub fetched_tip: Option<Oid>,
    pub commit_oid: Oid,
    pub commit_published: PublishedState,
}

impl UncertainPush {
    pub(super) fn exists(store_dir: &Path) -> Result<bool, Error> {
        regular_file_exists(
            store_dir,
            layout::BOARD_UNCERTAIN_PUSH,
            layout::BOARD_UNCERTAIN_PUSH,
        )
    }

    pub fn read(store_dir: &Path) -> Result<Option<Self>, Error> {
        let path = store_dir.join(layout::BOARD_UNCERTAIN_PUSH);
        let Some(obj) = read_regular_json(&path, MAX_BOARD_META_BYTES)? else {
            return Ok(None);
        };
        let binding_epoch = require_u64(&obj, "binding_epoch", &path)?;
        if binding_epoch == 0 {
            return Err(Error::Config(format!(
                "{}: `binding_epoch` must be at least 1",
                path.display()
            )));
        }
        let endpoint = require_str(&obj, "endpoint", &path)?.to_owned();
        if endpoint.is_empty() || has_control(&endpoint) {
            return Err(Error::Config(format!(
                "{}: invalid `endpoint`",
                path.display()
            )));
        }
        let fetched_tip = match optional_str(&obj, "fetched_tip", &path)? {
            Some(raw) => Some(Oid::parse(&raw).ok_or_else(|| {
                Error::Config(format!("{}: invalid fetched_tip {raw:?}", path.display()))
            })?),
            None => None,
        };
        let commit_raw = require_str(&obj, "commit_oid", &path)?;
        let commit_oid = Oid::parse(commit_raw).ok_or_else(|| {
            Error::Config(format!(
                "{}: invalid commit_oid {commit_raw:?}",
                path.display()
            ))
        })?;
        let Some(Value::Object(pub_obj)) = obj.get("commit_published") else {
            return Err(Error::Config(format!(
                "{}: missing `commit_published`",
                path.display()
            )));
        };
        let commit_published = PublishedState::from_object(pub_obj, &path)?;
        Ok(Some(Self {
            binding_epoch,
            endpoint,
            fetched_tip,
            commit_oid,
            commit_published,
        }))
    }

    pub(super) fn write_existing(
        &self,
        store_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<(), Error> {
        if self.binding_epoch == 0 {
            return Err(Error::Config(
                "uncertain-push binding_epoch must be at least 1".to_owned(),
            ));
        }
        if self.endpoint.is_empty() || has_control(&self.endpoint) {
            return Err(Error::Config(
                "uncertain-push endpoint must be non-empty without control characters".to_owned(),
            ));
        }
        let obj = Fields::new()
            .with("binding_epoch", encode_u64(self.binding_epoch))
            .with("endpoint", self.endpoint.as_str())
            .with("fetched_tip", self.fetched_tip.as_ref().map(Oid::as_str))
            .with("commit_oid", self.commit_oid.as_str())
            .with("commit_published", self.commit_published.to_value()?);
        let text = json::write(&obj.into_value(), Format::COMPACT)?;
        write_existing_atomic(
            store_dir,
            layout::BOARD_UNCERTAIN_PUSH,
            text.as_bytes(),
            MAX_BOARD_META_BYTES,
            failpoints,
        )
    }

    pub(super) fn clear_existing(store_dir: &Path, failpoints: &Failpoints) -> Result<(), Error> {
        remove_existing_atomic(store_dir, layout::BOARD_UNCERTAIN_PUSH, failpoints)
    }
}
