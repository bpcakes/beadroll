use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

use beadroll_core::board::{BoardManifest, BoardManifestError, is_valid_board_ref};
use beadroll_core::json::Value;
use beadroll_core::published::MANIFEST;
use beadroll_core::text::strip;
use beadroll_git::{
    Ended, EndpointCheck, EndpointError, IoError, ObjectFormat, ObjectKind, Oid, ReadError,
    SshDefault, VerifiedEndpoint, board_sync_env, local_damage, verify_detached_endpoint,
};
use beadroll_store::{BoardTransportLock, Endpoint, StagedBoardDir, Workspace, hex_token, layout};

use super::helpers::Helpers;
use super::known::KnownObjects;
use super::read::{BoundedBlob, allow_fallback};
use super::{Link, LinkKind, SyncDirection};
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
    pub(crate) last_manifest: Option<BoardManifest>,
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
                last_manifest: None,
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
            LinkKind::Board(board) => board.last_manifest.as_ref(),
            LinkKind::Tracker { .. } => None,
        }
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
        self.ensure_board_repository(wanted)?;
        let needs_verify = match &self.kind {
            LinkKind::Board(board) => board.verified.is_none(),
            LinkKind::Tracker { .. } => false,
        };
        if needs_verify {
            let (remote_raw, expected_endpoint, ssh_command) = match &self.kind {
                LinkKind::Board(board) => (
                    board.remote_raw.clone(),
                    board.expected_endpoint.clone(),
                    board.ssh_command.clone(),
                ),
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
                EndpointError::Git(git_err) if local_damage(&git_err.to_string()) => {
                    self.damage(&git_err.to_string())
                }
                other => map_endpoint_error(other),
            })?;
            self.env = verified.env.clone();
            self.remote_name = verified.remote_name().to_owned();
            self.helpers = Helpers::new(&self.env);
            if let LinkKind::Board(board) = &mut self.kind {
                board.verified = Some(verified);
            }
        }
        Ok(())
    }

    fn ensure_board_repository(&self, format: ObjectFormat) -> Result<(), Error> {
        let complete = ["HEAD", "config", "objects", "refs"]
            .iter()
            .all(|part| self.git_dir.join(part).exists());
        if complete {
            return Ok(());
        }
        let args: Vec<OsString> = vec![
            OsString::from("init"),
            OsString::from("--quiet"),
            OsString::from("--bare"),
            OsString::from("--template="),
            OsString::from("--shared=0600"),
            OsString::from(format!("--object-format={format}")),
            self.git_dir.clone().into_os_string(),
        ];
        let created = self.ws.settings.git.git(&args).run()?;
        if !created.success() && !self.git_dir.join("HEAD").exists() {
            let said = String::from_utf8_lossy(&created.stderr);
            return Err(Error::GitError(strip(&said).to_owned()));
        }
        Ok(())
    }

    pub(crate) fn check_board_manifest(&mut self, tip: &Oid) -> Result<(), Error> {
        let policy = match &self.kind {
            LinkKind::Board(board) => board.policy.clone(),
            LinkKind::Tracker { .. } => return Ok(()),
        };
        let (shown_ref, url) = (self.ref_name.clone(), self.url_text());
        let Some(bytes) = self.read_board_manifest_bytes(tip)? else {
            return Err(Error::ManifestMissing(format!(
                "{shown_ref} on {url} has no manifest; refusing to adopt it"
            )));
        };
        let manifest = BoardManifest::parse(&bytes)
            .map_err(|err| map_board_manifest_error(err, &shown_ref, &url))?;
        match &policy {
            BoardManifestPolicy::Discover { expected_kind } => {
                manifest
                    .validate_against(expected_kind, None, None)
                    .map_err(|err| map_board_manifest_error(err, &shown_ref, &url))?;
            }
            BoardManifestPolicy::Pinned {
                kind,
                workspace,
                prefix,
            } => {
                manifest
                    .validate_against(kind, Some(workspace), Some(prefix))
                    .map_err(|err| map_board_manifest_error(err, &shown_ref, &url))?;
            }
        }
        if let LinkKind::Board(board) = &mut self.kind {
            board.last_manifest = Some(manifest);
        }
        Ok(())
    }

    fn read_board_manifest_bytes(&mut self, tip: &Oid) -> Result<Option<Vec<u8>>, Error> {
        let name = format!("{tip}:{MANIFEST}");
        let oid = match self.helpers.objects.header(&name) {
            Ok(header) if header.kind == ObjectKind::Blob => Some(header.oid),
            Ok(_) => None,
            Err(ReadError::Missing) => None,
            Err(error) => {
                allow_fallback(error)?;
                let rev =
                    self.run(&[OsStr::new("rev-parse"), "--verify".as_ref(), name.as_ref()])?;
                if rev.success() {
                    Some(Self::parse_oid(&rev.stdout_text())?)
                } else {
                    match self.lost(tip, Some(&name), &rev)? {
                        Some(lost) => return Err(self.damage(&lost)),
                        None => None,
                    }
                }
            }
        };
        let Some(oid) = oid else {
            return Ok(None);
        };
        match self.blob_bounded(tip, &oid, MAX_BOARD_MANIFEST_BYTES)? {
            BoundedBlob::Bytes(bytes) => Ok(Some(bytes)),
            BoundedBlob::TooLarge => Err(Error::ManifestMissing(format!(
                "{} on {} has an oversized manifest",
                self.ref_name,
                self.url_text()
            ))),
        }
    }

    pub(crate) fn has_commit(&mut self, oid: &Oid) -> Result<bool, Error> {
        match self.helpers.objects.header(oid.as_str()) {
            Ok(header) => Ok(header.kind == ObjectKind::Commit),
            Err(ReadError::Missing) => Ok(false),
            Err(error) => {
                allow_fallback(error)?;
                match self.object_header(oid, None)? {
                    Some(header) => Ok(header.kind == ObjectKind::Commit),
                    None => Ok(false),
                }
            }
        }
    }

    pub(crate) fn is_ancestor(&mut self, ancestor: &Oid, descendant: &Oid) -> Result<bool, Error> {
        let out = self.run(&[
            OsStr::new("merge-base"),
            OsStr::new("--is-ancestor"),
            ancestor.as_ref(),
            descendant.as_ref(),
        ])?;
        match out.ended {
            Ended::Exit(0) => Ok(true),
            Ended::Exit(1) => Ok(false),
            _ => {
                let said = String::from_utf8_lossy(&out.stderr);
                let said = strip(&said);
                if local_damage(said) {
                    return Err(self.damage(said));
                }
                let desc_ok = self.run(&[
                    OsStr::new("cat-file"),
                    OsStr::new("-e"),
                    descendant.as_ref(),
                ])?;
                if !desc_ok.success() {
                    return Err(self.damage(&format!(
                        "fetched commit {descendant} is missing from sync.git"
                    )));
                }
                let anc_check =
                    self.run(&[OsStr::new("cat-file"), OsStr::new("-e"), ancestor.as_ref()])?;
                let anc_said = String::from_utf8_lossy(&anc_check.stderr);
                if local_damage(strip(&anc_said)) {
                    return Err(self.damage(strip(&anc_said)));
                }
                if !anc_check.success() {
                    return Ok(false);
                }
                Err(Error::GitError(format!(
                    "git merge-base --is-ancestor failed: {said}"
                )))
            }
        }
    }

    pub(crate) fn object_size(&mut self, tip: &Oid, oid: &Oid) -> Result<u64, Error> {
        match self.helpers.objects.header(oid.as_str()) {
            Ok(header) if header.kind == ObjectKind::Blob => {
                if let Some(size) = header.size {
                    return Ok(size);
                }
                return Ok(self.blob(tip, oid)?.len() as u64);
            }
            Ok(header) => {
                return Err(Error::RemoteDamaged(format!(
                    "{} on {} at {tip} references {} object {oid} as a blob",
                    self.ref_name,
                    self.url_text(),
                    header.kind
                )));
            }
            Err(error) => allow_fallback(error)?,
        }
        match self.object_header(oid, Some(tip))? {
            Some(header) if header.kind == ObjectKind::Blob => match header.size {
                Some(size) => Ok(size),
                None => Ok(self.blob(tip, oid)?.len() as u64),
            },
            Some(header) => Err(Error::RemoteDamaged(format!(
                "{} on {} at {tip} references {} object {oid} as a blob",
                self.ref_name,
                self.url_text(),
                header.kind
            ))),
            None => Err(self.damage(&format!("blob {oid} is missing from sync.git"))),
        }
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
