use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::Path;

use beadroll_core::board::{BoardManifest, is_valid_board_ref};
use beadroll_core::id::ReplicaId;
use beadroll_git::{
    EndpointCheck, IoError, ObjectFormat, Oid, SshDefault, VerifiedEndpoint, board_local_damage,
    board_sync_env, local_damage, verify_detached_endpoint,
};
use beadroll_store::{BoardTransportLock, Endpoint, StagedBoardDir, Workspace, hex_token, layout};

use super::board_cache::{check_sync_git_real_dir, map_board_endpoint_error};
use super::board_publish::ensure_bare_repo;
use super::helpers::Helpers;
use super::known::KnownObjects;
use super::{JournalFormat, Link, LinkKind, SyncDirection};
use crate::error::Error;
use crate::tx::Spent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoardManifestPolicy {
    Discover {
        expected_kind: String,
    },
    Pinned {
        kind: String,
        workspace: String,
        prefix: String,
    },
}

#[derive(Debug)]
pub(crate) enum BoardTransportWitness<'a> {
    Installed(&'a BoardTransportLock<'a>),
    Staged(&'a StagedBoardDir),
}

pub(super) fn is_board_local_fs_error(git_dir: &Path, said: &str) -> bool {
    let git_dir_s = git_dir.to_string_lossy();
    said.split(['\n', '\r']).any(|line| {
        let line = line.trim_start();
        if line.starts_with("remote:") || line.contains("upload-pack:") {
            return false;
        }
        // Only classify Git's own diagnostics (direct stderr or wrapped `git <cmd>:`),
        // never SSH client output such as `ssh:` or `update_known_hosts:`.
        let is_git_line = line.starts_with("fatal:")
            || line.starts_with("error:")
            || line.contains(": fatal:")
            || line.contains(": error:");
        if !is_git_line {
            return false;
        }
        if line.contains("No space left on device")
            || line.contains("Read-only file system")
            || line.contains("Disk quota exceeded")
            || line.contains("Disc quota exceeded")
        {
            return true;
        }
        line.contains("Permission denied")
            && (line.contains(git_dir_s.as_ref())
                || line.contains("refs/beads/")
                || line.contains("objects/")
                || line.contains("packed-refs"))
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BoardFetchDirtyState {
    #[default]
    Untouched,
    Marked,
    MarkFailed,
}

pub(crate) fn board_sync_command(alias: Option<&str>) -> std::borrow::Cow<'static, str> {
    match alias {
        Some(alias) => format!("bead board sync --board {alias}").into(),
        None => "bead board sync".into(),
    }
}

#[derive(Debug)]
pub(crate) struct BoardLinkState<'a> {
    sync_alias: Option<&'a str>,
    pub(crate) witness: BoardTransportWitness<'a>,
    pub(crate) pinned_object_format: ObjectFormat,
    pub(crate) policy: BoardManifestPolicy,
    pub(crate) remote_raw: String,
    pub(crate) expected_endpoint: String,
    pub(crate) ssh_command: Option<String>,
    pub(crate) verified: Option<VerifiedEndpoint>,
    pub(crate) validated_manifest: Option<(Oid, Oid, BoardManifest)>,
    pub(crate) last_push_format_mismatch: bool,
    pub(crate) last_fetch_format_mismatch: bool,
    pub(crate) last_fetch_dirty: BoardFetchDirtyState,
}

pub(crate) struct StagedBoardLinkSpec<'a> {
    pub(crate) ws: &'a Workspace,
    pub(crate) staged: &'a StagedBoardDir,
    pub(crate) ref_name: &'a str,
    pub(crate) remote_raw: &'a str,
    pub(crate) expected_endpoint: &'a str,
    pub(crate) ssh_command: Option<&'a str>,
    pub(crate) object_format: ObjectFormat,
    pub(crate) direction: SyncDirection,
    pub(crate) policy: BoardManifestPolicy,
}

struct BoardLinkSpec<'a> {
    ws: &'a Workspace,
    witness: BoardTransportWitness<'a>,
    ref_name: &'a str,
    remote_raw: &'a str,
    expected_endpoint: &'a str,
    ssh_command: Option<&'a str>,
    pinned_object_format: ObjectFormat,
    direction: SyncDirection,
    policy: BoardManifestPolicy,
}

impl<'a> Link<'a> {
    pub(crate) fn new_board(
        transport: &'a BoardTransportLock<'a>,
        direction: SyncDirection,
    ) -> Result<Link<'a>, Error> {
        let binding = transport.binding();
        let ws = transport.store().workspace();
        let policy = BoardManifestPolicy::Pinned {
            kind: binding.kind.clone(),
            workspace: binding.workspace.clone(),
            prefix: binding.prefix.clone(),
        };
        Self::build_board_link(BoardLinkSpec {
            ws,
            witness: BoardTransportWitness::Installed(transport),
            ref_name: &binding.ref_name,
            remote_raw: &binding.remote,
            expected_endpoint: &binding.endpoint,
            ssh_command: binding.ssh_command.as_deref(),
            pinned_object_format: binding.object_format,
            direction,
            policy,
        })
    }

    pub(crate) fn new_board_staged(spec: StagedBoardLinkSpec<'a>) -> Result<Link<'a>, Error> {
        Self::build_board_link(BoardLinkSpec {
            ws: spec.ws,
            witness: BoardTransportWitness::Staged(spec.staged),
            ref_name: spec.ref_name,
            remote_raw: spec.remote_raw,
            expected_endpoint: spec.expected_endpoint,
            ssh_command: spec.ssh_command,
            pinned_object_format: spec.object_format,
            direction: spec.direction,
            policy: spec.policy,
        })
    }

    fn build_board_link(spec: BoardLinkSpec<'a>) -> Result<Link<'a>, Error> {
        if !is_valid_board_ref(spec.ref_name) {
            return Err(Error::Store(beadroll_store::Error::Config(format!(
                "invalid board ref {:?}",
                spec.ref_name
            ))));
        }
        let endpoint = Endpoint::at(spec.remote_raw)?;
        let git_dir = spec.ws.dir.join(layout::SYNC_GIT);
        let env = board_sync_env(
            &spec.ws.settings.git,
            &git_dir,
            spec.ssh_command.map(OsStr::new),
            SshDefault::PreserveConfig,
            &[],
        )?;
        Ok(Link {
            ws: spec.ws,
            endpoint,
            kind: LinkKind::Board(Box::new(BoardLinkState {
                sync_alias: None,
                witness: spec.witness,
                pinned_object_format: spec.pinned_object_format,
                policy: spec.policy,
                remote_raw: spec.remote_raw.to_owned(),
                expected_endpoint: spec.expected_endpoint.to_owned(),
                ssh_command: spec.ssh_command.map(str::to_owned),
                verified: None,
                validated_manifest: None,
                last_push_format_mismatch: false,
                last_fetch_format_mismatch: false,
                last_fetch_dirty: BoardFetchDirtyState::Untouched,
            })),
            direction: spec.direction,
            remote_name: String::new(),
            ref_name: spec.ref_name.to_owned(),
            git_dir,
            helpers: Helpers::new(&env),
            env,
            object_format: Some(spec.pinned_object_format),
            last_error: String::new(),
            remote_counts: HashMap::new(),
            forks: Vec::new(),
            rebuilt: None,
            last_commit: None,
            memo: None,
            known: KnownObjects::default(),
            hashed: Vec::new(),
            reused_trees: Vec::new(),
            retained: Spent::default(),
        })
    }

    pub(crate) fn set_board_sync_alias(&mut self, alias: Option<&'a str>) {
        if let LinkKind::Board(board) = &mut self.kind {
            board.sync_alias = alias;
        }
    }

    pub(crate) fn board_sync_command(&self) -> std::borrow::Cow<'static, str> {
        board_sync_command(match &self.kind {
            LinkKind::Board(board) => board.sync_alias,
            LinkKind::Tracker { .. } => None,
        })
    }

    pub(crate) fn board_manifest(&self) -> Option<&BoardManifest> {
        match &self.kind {
            LinkKind::Board(board) => board.validated_manifest.as_ref().map(|(_, _, m)| m),
            LinkKind::Tracker { .. } => None,
        }
    }

    pub(crate) fn validated_manifest_oid(&self, tip: &Oid) -> Option<&Oid> {
        match &self.kind {
            LinkKind::Board(board) => board
                .validated_manifest
                .as_ref()
                .filter(|(vtip, _, _)| vtip == tip)
                .map(|(_, oid, _)| oid),
            LinkKind::Tracker { .. } => None,
        }
    }

    pub(super) fn is_board_local_fs_output(&self, out: &beadroll_git::Output) -> bool {
        if self.format() != JournalFormat::Board {
            return false;
        }
        let said = String::from_utf8_lossy(&out.stderr);
        is_board_local_fs_error(&self.git_dir, beadroll_core::text::strip(&said))
    }

    pub(super) fn is_local_damage(&self, said: &str) -> bool {
        match self.format() {
            JournalFormat::Tracker => local_damage(said),
            JournalFormat::Board => {
                if is_board_local_fs_error(&self.git_dir, said) {
                    return false;
                }
                if board_local_damage(said) {
                    return true;
                }
                let packed = self.git_dir.join("packed-refs");
                let packed_s = packed.to_string_lossy();
                let config = self.git_dir.join("config");
                let config_s = config.to_string_lossy();
                said.split(['\n', '\r']).any(|line| {
                    let line = line.trim_start();
                    !line.starts_with("remote:")
                        && !line.contains("upload-pack:")
                        && (line.contains(packed_s.as_ref()) || line.contains(config_s.as_ref()))
                })
            }
        }
    }

    pub(crate) fn take_board_format_mismatch(&mut self) -> bool {
        match &mut self.kind {
            LinkKind::Board(board) => std::mem::take(&mut board.last_fetch_format_mismatch),
            LinkKind::Tracker { .. } => false,
        }
    }

    pub(super) fn mark_board_pre_fetch_dirty(&mut self) -> Result<(), Error> {
        let LinkKind::Board(board) = &mut self.kind else {
            return Ok(());
        };
        let BoardTransportWitness::Installed(lock) = board.witness else {
            return Ok(());
        };
        let result = match lock.is_publication_dirty() {
            Ok(true) => lock.flush_publication_dirty_dir(),
            Ok(false) => lock.mark_publication_dirty(),
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => {
                board.last_fetch_dirty = BoardFetchDirtyState::Marked;
                Ok(())
            }
            Err(err) => {
                board.last_fetch_dirty = BoardFetchDirtyState::MarkFailed;
                Err(err.into())
            }
        }
    }

    pub(crate) fn take_board_fetch_dirty(&mut self) -> BoardFetchDirtyState {
        match &mut self.kind {
            LinkKind::Board(board) => std::mem::take(&mut board.last_fetch_dirty),
            LinkKind::Tracker { .. } => BoardFetchDirtyState::Untouched,
        }
    }

    pub(crate) fn board_transport_lock(&self) -> Option<&BoardTransportLock<'a>> {
        match &self.kind {
            LinkKind::Board(board) => match board.witness {
                BoardTransportWitness::Installed(lock) => Some(lock),
                BoardTransportWitness::Staged(_) => None,
            },
            LinkKind::Tracker { .. } => None,
        }
    }

    pub(super) fn verify_board_root_listing(&self, tip: &Oid) -> Result<(), Error> {
        if !self.known.board_root_structure_ok() {
            return Err(self.remote_tree_damaged(
                tip,
                "contains duplicate or invalid reserved or journal segment entries",
            ));
        }
        let Some(validated_oid) = self.validated_manifest_oid(tip) else {
            return Err(Error::ManifestMissing(format!(
                "{} on {} at {tip} has no validated manifest",
                self.ref_name,
                self.url_text()
            )));
        };
        if self.known.manifest_oid() != Some(validated_oid) {
            return Err(self.remote_tree_damaged(
                tip,
                "contains a manifest entry that does not match the validated manifest blob",
            ));
        }
        Ok(())
    }

    pub(crate) fn pinned_object_format(&self) -> Option<ObjectFormat> {
        match &self.kind {
            LinkKind::Board(board) => Some(board.pinned_object_format),
            LinkKind::Tracker { .. } => None,
        }
    }

    pub(crate) fn listed_board_replicas(&self) -> BTreeSet<ReplicaId> {
        self.known.board_replica_dirs()
    }

    pub(crate) fn prepare_board_repository(&mut self) -> Result<(), Error> {
        let wanted = match &self.kind {
            LinkKind::Board(board) => board.pinned_object_format,
            LinkKind::Tracker { .. } => return Ok(()),
        };
        check_sync_git_real_dir(&self.git_dir)?;
        if self.stored_format_differs(wanted)? {
            self.before_replacement();
            let stale = self
                .git_dir
                .with_file_name(format!(".sync.{}.stale", hex_token(32)));
            match std::fs::rename(&self.git_dir, &stale) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(IoError::at(&error, &stale).into());
                }
                _ => {}
            }
            let _ = std::fs::remove_dir_all(&stale);
        }
        self.object_format = Some(wanted);
        ensure_bare_repo(&self.ws.settings.git, &self.git_dir, wanted)?;
        self.verify_board_endpoint()
    }

    pub(crate) fn verify_board_endpoint(&mut self) -> Result<(), Error> {
        let (remote_raw, expected_endpoint, ssh_command) = match &mut self.kind {
            LinkKind::Board(board) => {
                let _ = board.verified.take();
                (
                    board.remote_raw.clone(),
                    board.expected_endpoint.clone(),
                    board.ssh_command.clone(),
                )
            }
            LinkKind::Tracker { .. } => return Ok(()),
        };
        let verified = verify_detached_endpoint(
            &self.ws.settings.git,
            &hex_token(16),
            &self.git_dir,
            OsStr::new(&remote_raw),
            EndpointCheck::Pinned {
                expected_endpoint: &expected_endpoint,
            },
            ssh_command.as_deref().map(OsStr::new),
        )
        .map_err(|error| map_board_endpoint_error(&self.git_dir, error))?;
        if self.env != verified.env {
            self.helpers.stop();
            self.env = verified.env.clone();
            self.helpers = Helpers::new(&self.env);
        }
        self.remote_name = verified.remote_name().to_owned();
        if let LinkKind::Board(board) = &mut self.kind {
            board.verified = Some(verified);
        }
        Ok(())
    }
}
