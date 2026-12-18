use std::path::Path;

use beadroll_core::board::{
    BOARD_FORMAT, board_store_id, is_valid_board_kind, is_valid_board_prefix, is_valid_board_ref,
    is_valid_board_workspace,
};
use beadroll_core::id::ReplicaId;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_git::ObjectFormat;

use super::io::{
    MAX_BOARD_BINDING_BYTES, PreparedBoardFile, encode_u64, has_control, is_hex16, optional_str,
    read_regular_json, require_str, require_u64,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::layout;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardBinding {
    pub format: i64,
    pub kind: String,
    pub store_id: String,
    pub generation: String,
    pub binding_epoch: u64,
    pub replica: ReplicaId,
    pub workspace: String,
    pub prefix: String,
    pub object_format: ObjectFormat,
    pub ref_name: String,
    pub remote: String,
    pub endpoint: String,
    pub ssh_command: Option<String>,
}

pub fn validate_board_ssh_command(cmd: &str) -> Result<(), Error> {
    if cmd.is_empty() || has_control(cmd) {
        return Err(Error::Config(
            "board binding ssh_command must be non-empty without control characters".to_owned(),
        ));
    }
    Ok(())
}

impl BoardBinding {
    pub fn dir_name(&self) -> String {
        format!("{}-{}", self.store_id, self.generation)
    }

    pub(super) fn same_immutable_identity(&self, other: &Self) -> bool {
        self.format == other.format
            && self.kind == other.kind
            && self.store_id == other.store_id
            && self.generation == other.generation
            && self.workspace == other.workspace
            && self.ref_name == other.ref_name
            && self.prefix == other.prefix
            && self.object_format == other.object_format
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.format != BOARD_FORMAT {
            return Err(Error::Config(format!(
                "unsupported board binding format {}",
                self.format
            )));
        }
        if !is_valid_board_kind(&self.kind) {
            return Err(Error::Config(format!(
                "invalid board binding kind {:?}",
                self.kind
            )));
        }
        if !is_valid_board_workspace(&self.workspace) {
            return Err(Error::Config(format!(
                "invalid board binding workspace {:?}",
                self.workspace
            )));
        }
        if !is_valid_board_prefix(&self.prefix) {
            return Err(Error::Config(format!(
                "invalid board binding prefix {:?}",
                self.prefix
            )));
        }
        if !is_valid_board_ref(&self.ref_name) {
            return Err(Error::Config(format!(
                "invalid board binding ref {:?}",
                self.ref_name
            )));
        }
        let expected_id = board_store_id(&self.ref_name, &self.workspace);
        if self.store_id != expected_id {
            return Err(Error::Config(format!(
                "board binding store_id {:?} does not match ref and workspace",
                self.store_id
            )));
        }
        if !is_hex16(&self.generation) {
            return Err(Error::Config(format!(
                "invalid board binding generation {:?}",
                self.generation
            )));
        }
        if self.binding_epoch == 0 {
            return Err(Error::Config(
                "board binding_epoch must be at least 1".to_owned(),
            ));
        }
        if self.remote.is_empty()
            || self.endpoint.is_empty()
            || has_control(&self.remote)
            || has_control(&self.endpoint)
        {
            return Err(Error::Config(
                "board binding remote and endpoint must be non-empty without control characters"
                    .to_owned(),
            ));
        }
        if let Some(cmd) = &self.ssh_command {
            validate_board_ssh_command(cmd)?;
        }
        Ok(())
    }

    fn serialize_json(&self) -> Result<String, Error> {
        self.validate()?;
        let mut obj = Object::new();
        obj.insert("format".to_owned(), Value::from(self.format));
        obj.insert("kind".to_owned(), Value::from(self.kind.as_str()));
        obj.insert("store_id".to_owned(), Value::from(self.store_id.as_str()));
        obj.insert(
            "generation".to_owned(),
            Value::from(self.generation.as_str()),
        );
        obj.insert("binding_epoch".to_owned(), encode_u64(self.binding_epoch));
        obj.insert("replica".to_owned(), Value::from(self.replica.as_str()));
        obj.insert("workspace".to_owned(), Value::from(self.workspace.as_str()));
        obj.insert("prefix".to_owned(), Value::from(self.prefix.as_str()));
        obj.insert(
            "object_format".to_owned(),
            Value::from(self.object_format.as_str()),
        );
        obj.insert("ref_name".to_owned(), Value::from(self.ref_name.as_str()));
        obj.insert("remote".to_owned(), Value::from(self.remote.as_str()));
        obj.insert("endpoint".to_owned(), Value::from(self.endpoint.as_str()));
        obj.insert(
            "ssh_command".to_owned(),
            match &self.ssh_command {
                Some(cmd) => Value::from(cmd.as_str()),
                None => Value::Null,
            },
        );
        let text = json::write(&Value::from(obj), Format::INDENTED)?;
        if text.len() as u64 > MAX_BOARD_BINDING_BYTES {
            return Err(Error::Config(format!(
                "board binding exceeds maximum size ({MAX_BOARD_BINDING_BYTES} bytes)"
            )));
        }
        Ok(text)
    }

    pub fn validate_serialized(&self) -> Result<(), Error> {
        self.serialize_json().map(|_| ())
    }

    pub fn read(store_dir: &Path) -> Result<Option<Self>, Error> {
        let path = store_dir.join(layout::BOARD_BINDING);
        let Some(obj) = read_regular_json(&path, MAX_BOARD_BINDING_BYTES)? else {
            return Ok(None);
        };
        let format = obj
            .get("format")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::Config(format!("{}: missing `format`", path.display())))?;
        let kind = require_str(&obj, "kind", &path)?.to_owned();
        let store_id = require_str(&obj, "store_id", &path)?.to_owned();
        let generation = require_str(&obj, "generation", &path)?.to_owned();
        let binding_epoch = require_u64(&obj, "binding_epoch", &path)?;
        let replica_raw = require_str(&obj, "replica", &path)?;
        let replica = ReplicaId::parse(replica_raw).ok_or_else(|| {
            Error::Config(format!(
                "{}: invalid replica {replica_raw:?}",
                path.display()
            ))
        })?;
        let workspace = require_str(&obj, "workspace", &path)?.to_owned();
        let prefix = require_str(&obj, "prefix", &path)?.to_owned();
        let object_format_raw = require_str(&obj, "object_format", &path)?;
        let object_format = match object_format_raw {
            "sha1" => ObjectFormat::Sha1,
            "sha256" => ObjectFormat::Sha256,
            other => {
                return Err(Error::Config(format!(
                    "{}: invalid object_format {other:?}",
                    path.display()
                )));
            }
        };
        let ref_name = require_str(&obj, "ref_name", &path)?.to_owned();
        let remote = require_str(&obj, "remote", &path)?.to_owned();
        let endpoint = require_str(&obj, "endpoint", &path)?.to_owned();
        let ssh_command = optional_str(&obj, "ssh_command", &path)?;
        let binding = Self {
            format,
            kind,
            store_id,
            generation,
            binding_epoch,
            replica,
            workspace,
            prefix,
            object_format,
            ref_name,
            remote,
            endpoint,
            ssh_command,
        };
        binding.validate()?;
        Ok(Some(binding))
    }

    pub(super) fn prepare_existing(
        &self,
        store_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<PreparedBoardFile, Error> {
        let text = self.serialize_json()?;
        PreparedBoardFile::prepare(
            store_dir,
            layout::BOARD_BINDING,
            text.as_bytes(),
            MAX_BOARD_BINDING_BYTES,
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
