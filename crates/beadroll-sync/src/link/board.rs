use std::collections::HashMap;
use std::ffi::OsStr;

use beadroll_core::board::{BoardManifest, BoardManifestError, is_valid_board_ref};
use beadroll_core::json::Value;
use beadroll_core::published::MANIFEST;
use beadroll_core::text::strip;
use beadroll_git::{
    EndpointCheck, EndpointError, IoError, ObjectFormat, ObjectKind, Oid, SshDefault,
    VerifiedEndpoint, WalkError, board_local_damage, board_sync_env, local_damage, root_tree,
    verify_detached_endpoint,
};
use beadroll_store::{BoardTransportLock, Endpoint, StagedBoardDir, Workspace, hex_token, layout};

use super::board_publish::ensure_bare_repo;
use super::helpers::Helpers;
use super::known::KnownObjects;
use super::read::{BoundedBlob, allow_fallback};
use super::{JournalFormat, Link, LinkKind, SyncDirection};
use crate::error::Error;
use crate::tx::Spent;

const MAX_BOARD_MANIFEST_BYTES: usize = 256 * 1024;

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

pub(crate) fn map_endpoint_error(error: EndpointError) -> Error {
    match error {
        EndpointError::Rejected(message) => Error::Store(beadroll_store::Error::Config(message)),
        EndpointError::Git(error) => error.into(),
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
            JournalFormat::Board => board_local_damage(said),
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

    pub(crate) fn prepare_board_repository(&mut self) -> Result<(), Error> {
        let wanted = match &self.kind {
            LinkKind::Board(board) => board.pinned_object_format,
            LinkKind::Tracker { .. } => return Ok(()),
        };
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
        .map_err(|error| match error {
            EndpointError::Git(git_err) if board_local_damage(&git_err.to_string()) => {
                self.damage(&git_err.to_string())
            }
            other => map_endpoint_error(other),
        })?;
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

    pub(crate) fn check_board_manifest(&mut self, tip: &Oid) -> Result<(), Error> {
        let policy = match &self.kind {
            LinkKind::Board(board) => board.policy.clone(),
            LinkKind::Tracker { .. } => return Ok(()),
        };
        self.verify_board_root_objects(tip)?;
        let (shown_ref, url) = (self.ref_name.clone(), self.url_text());
        let Some((manifest_oid, bytes)) = self.read_board_manifest(tip)? else {
            return Err(Error::ManifestMissing(format!(
                "{shown_ref} on {url} has no manifest; refusing to adopt it"
            )));
        };
        let validated = BoardManifest::parse(&bytes).and_then(|manifest| {
            match &policy {
                BoardManifestPolicy::Discover { expected_kind } => {
                    manifest.validate_against(expected_kind, None, None)?;
                }
                BoardManifestPolicy::Pinned {
                    kind,
                    workspace,
                    prefix,
                } => {
                    manifest.validate_against(kind, Some(workspace), Some(prefix))?;
                }
            }
            Ok(manifest)
        });
        let manifest = match validated {
            Ok(manifest) => manifest,
            Err(err) => {
                return Err(map_board_manifest_error(err, &shown_ref, &url));
            }
        };
        if let LinkKind::Board(board) = &mut self.kind {
            board.validated_manifest = Some((tip.clone(), manifest_oid, manifest));
        }
        Ok(())
    }

    fn verify_board_root_objects(&mut self, tip: &Oid) -> Result<(), Error> {
        match root_tree(&mut self.helpers.objects, tip) {
            Ok(_) => return Ok(()),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(WalkError::MalformedCommit) => {}
            Err(error) => {
                return Err(self.walk_error(
                    tip,
                    error.map_read(|error| Error::GitError(error.to_string())),
                ));
            }
        }
        let root = self
            .fallback_root_tree(tip)
            .map_err(|error| self.walk_error(tip, error))?;
        if !root.matches_name() {
            return Err(self.damage(&format!(
                "{} {} does not hash to its name",
                root.kind, root.oid
            )));
        }
        if root.kind != ObjectKind::Tree {
            return Err(self.walk_error(
                tip,
                WalkError::NotTree {
                    kind: root.kind,
                    oid: root.oid,
                },
            ));
        }
        Ok(())
    }

    fn verify_board_sync_fsck(&self, oid: &Oid) -> Result<(), Error> {
        let fsck = self.run(&[
            OsStr::new("fsck"),
            OsStr::new("--no-dangling"),
            OsStr::new("--no-reflogs"),
            OsStr::new("--no-progress"),
        ])?;
        if !fsck.success() && !fsck.killed() {
            let said = String::from_utf8_lossy(&fsck.stderr);
            let detail = strip(&said);
            let detail = if detail.is_empty() {
                format!("git fsck failed while verifying manifest blob {oid}")
            } else {
                detail.to_owned()
            };
            return Err(self.damage(&detail));
        }
        Ok(())
    }

    fn read_board_manifest(&mut self, tip: &Oid) -> Result<Option<(Oid, Vec<u8>)>, Error> {
        let name = format!("{tip}:{MANIFEST}");
        let oid = match self.helpers.objects.header(&name) {
            Ok(header) if header.kind == ObjectKind::Blob => Some(header.oid),
            Ok(header) => {
                if let Some(expected_oid) = self.fallback_manifest_blob_oid(tip, &name)? {
                    return Err(self.damage(&format!(
                        "{MANIFEST} is a blob ({expected_oid}) in tree {tip}, but {} is {}",
                        header.oid, header.kind
                    )));
                }
                None
            }
            Err(error) => {
                allow_fallback(error)?;
                self.fallback_manifest_blob_oid(tip, &name)?
            }
        };
        let Some(oid) = oid else {
            return Ok(None);
        };
        match self.blob_bounded(tip, &oid, MAX_BOARD_MANIFEST_BYTES)? {
            BoundedBlob::Bytes(bytes) => Ok(Some((oid, bytes))),
            BoundedBlob::TooLarge => {
                self.verify_board_sync_fsck(&oid)?;
                Err(Error::ManifestMissing(format!(
                    "{} on {} has an oversized manifest",
                    self.ref_name,
                    self.url_text()
                )))
            }
        }
    }

    fn fallback_manifest_blob_oid(&self, tip: &Oid, name: &str) -> Result<Option<Oid>, Error> {
        let ls = self.run(&[
            OsStr::new("ls-tree"),
            OsStr::new("-z"),
            OsStr::new("--full-tree"),
            tip.as_ref(),
            OsStr::new("--"),
            OsStr::new(MANIFEST),
        ])?;
        if !ls.success() {
            return match self.lost(tip, Some(name), &ls)? {
                Some(lost) => Err(self.damage(&lost)),
                None => Ok(None),
            };
        }
        if ls.stdout.is_empty() {
            return Ok(None);
        }
        let first = ls.stdout.split(|&b| b == 0).next().unwrap_or_default();
        let Some(tab) = first.iter().position(|&b| b == b'\t') else {
            return Err(self.damage("git ls-tree returned a malformed entry for manifest.json"));
        };
        let meta = std::str::from_utf8(&first[..tab])
            .map_err(|_| self.damage("git ls-tree returned non-UTF-8 metadata"))?;
        let mut parts = meta.split(' ');
        let _mode = parts.next();
        let kind = parts.next().unwrap_or_default();
        let oid_str = parts.next().unwrap_or_default();
        if kind != "blob" {
            return Ok(None);
        }
        Ok(Some(Self::parse_oid(oid_str)?))
    }
}

fn map_board_manifest_error(error: BoardManifestError, shown_ref: &str, url: &str) -> Error {
    match error {
        BoardManifestError::UnsupportedFormat(version) => Error::FormatUnsupported(format!(
            "{shown_ref} on {url} uses unsupported board format {version}"
        )),
        BoardManifestError::KindMismatch { found, expected } => Error::FormatUnsupported(format!(
            "{shown_ref} on {url} has board kind {found:?}, expected {expected:?}"
        )),
        BoardManifestError::WorkspaceMismatch { found, expected } => Error::WorkspaceMismatch {
            message: format!(
                "{shown_ref} on {url} belongs to board workspace {found:?}, expected {expected:?}"
            ),
            found: Value::from(found),
            adopt_eligible: false,
        },
        BoardManifestError::PrefixMismatch { found, expected } => Error::WorkspaceMismatch {
            message: format!(
                "{shown_ref} on {url} uses board prefix {found:?}, expected {expected:?}"
            ),
            found: Value::from(found),
            adopt_eligible: false,
        },
        BoardManifestError::Unreadable
        | BoardManifestError::InvalidWorkspace(_)
        | BoardManifestError::InvalidPrefix(_) => Error::ManifestMissing(format!(
            "{shown_ref} on {url} has an unreadable or invalid board manifest: {error}"
        )),
    }
}
