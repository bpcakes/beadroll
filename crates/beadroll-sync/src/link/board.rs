use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::Path;

use beadroll_core::board::{BoardManifest, is_valid_board_ref};
use beadroll_core::id::ReplicaId;
use beadroll_git::{
    EndpointCheck, EndpointError, IoError, ObjectFormat, Oid, SshDefault, VerifiedEndpoint,
    board_local_damage, board_sync_env, local_damage, verify_detached_endpoint,
};
use beadroll_store::{
    BoardTransportLock, Endpoint, Settings, StagedBoardDir, Workspace, hex_token, layout,
};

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

#[derive(Debug)]
pub(crate) struct BoardLinkState<'a> {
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

pub(crate) fn check_sync_git_real_dir(git_dir: &Path) -> Result<(), Error> {
    let existed = match std::fs::symlink_metadata(git_dir) {
        Ok(meta) if meta.file_type().is_dir() => true,
        Ok(_) => {
            return Err(Error::SyncRepoDamaged(format!(
                "board sync cache {} is not a real directory",
                git_dir.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(IoError::at(&err, git_dir).into()),
    };
    if !existed {
        return Ok(());
    }
    for forbidden in ["commondir", "gitdir"] {
        let entry = git_dir.join(forbidden);
        match std::fs::symlink_metadata(&entry) {
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache contains unexpected redirect file {}",
                    entry.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &entry).into()),
        }
    }
    for file_part in [
        "HEAD",
        "config",
        "packed-refs",
        layout::JOURNAL_MEMO,
        "refs/beads/remote",
    ] {
        let child = git_dir.join(file_part);
        match std::fs::symlink_metadata(&child) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} is not a regular file",
                    child.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &child).into()),
        }
    }
    for dir_part in [
        "objects",
        "refs",
        "objects/pack",
        "refs/beads",
        "refs/beads/fetch",
    ] {
        let child = git_dir.join(dir_part);
        match std::fs::symlink_metadata(&child) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::SyncRepoDamaged(format!(
                    "board sync cache entry {} is not a real directory",
                    child.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &child).into()),
        }
    }
    Ok(())
}

pub(crate) fn map_endpoint_error(error: EndpointError) -> Error {
    match error {
        EndpointError::Rejected(message) => Error::Store(beadroll_store::Error::Config(message)),
        EndpointError::Git(error) => error.into(),
    }
}

fn map_board_endpoint_error(git_dir: &Path, error: EndpointError) -> Error {
    match error {
        EndpointError::Git(git_err) => {
            let msg = git_err.to_string();
            let sync_config = git_dir.join("config");
            let sync_packed = git_dir.join("packed-refs");
            if board_local_damage(&msg)
                || msg.contains(sync_config.to_string_lossy().as_ref())
                || msg.contains(sync_packed.to_string_lossy().as_ref())
                || msg.contains("--local can only be used inside a git repository")
                || msg.contains("not a git repository")
            {
                Error::SyncRepoDamaged(format!(
                    "this machine's sync repository {} is damaged; it holds nothing that is not \
                     also in events/ or on the remote, so bead makes it again (the damaged one is \
                     kept beside it as sync.git.damaged-<time>); if this persists, delete it and \
                     run the command again. git said: {msg}",
                    git_dir.display()
                ))
            } else {
                map_endpoint_error(EndpointError::Git(git_err))
            }
        }
        other => map_endpoint_error(other),
    }
}

fn quarantine_board_sync_git(git_dir: &Path, stamp_ns: i128) -> Result<(), Error> {
    let aside = git_dir.with_file_name(format!("sync.git.damaged-{stamp_ns}"));
    match std::fs::rename(git_dir, &aside) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(IoError::at(&err, &aside).into()),
    }
}

pub(crate) fn verify_or_rebuild_board_sync_git(
    settings: &Settings,
    sync_git: &Path,
    object_format: ObjectFormat,
    remote_raw: &str,
    expected_endpoint: &str,
    ssh_command: Option<&str>,
) -> Result<(), Error> {
    let mut rebuilt = false;
    loop {
        let attempt = ensure_bare_repo(&settings.git, sync_git, object_format).and_then(|()| {
            verify_detached_endpoint(
                &settings.git,
                sync_git,
                OsStr::new(remote_raw),
                EndpointCheck::Pinned { expected_endpoint },
                ssh_command.map(OsStr::new),
            )
            .map(|verified| {
                let _ = verified.finish();
            })
            .map_err(|error| map_board_endpoint_error(sync_git, error))
        });
        match attempt {
            Ok(()) => return Ok(()),
            Err(Error::SyncRepoDamaged(_)) if !rebuilt => {
                rebuilt = true;
                quarantine_board_sync_git(sync_git, settings.clock.real_ns())?;
            }
            Err(err) => return Err(err),
        }
    }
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

    pub(super) fn is_local_damage(&self, said: &str) -> bool {
        match self.format() {
            JournalFormat::Tracker => local_damage(said),
            JournalFormat::Board => {
                if board_local_damage(said) {
                    return true;
                }
                let packed = self.git_dir.join("packed-refs");
                let packed_s = packed.to_string_lossy();
                let config = self.git_dir.join("config");
                let config_s = config.to_string_lossy();
                said.lines().any(|line| {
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
