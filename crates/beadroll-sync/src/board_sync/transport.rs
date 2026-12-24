use std::path::Path;

use beadroll_core::board::{BoardManifest, BoardManifestError};
use beadroll_core::json::Value;
use beadroll_git::ObjectFormat;
use beadroll_store::{
    BoardBinding, BoardStore, BoardTransportLock, Settings, StagedBoardDir, Workspace,
};

use super::remote::BoardRemote;
use crate::error::Error;
use crate::link::SyncDirection;

/// Where a command was told that a board is, or is to be.
#[derive(Clone, Copy)]
pub(crate) struct Address<'a> {
    pub(crate) remote: &'a str,
    pub(crate) ref_name: &'a str,
    /// What a relative path in `remote` starts from.
    pub(crate) caller_cwd: &'a Path,
    pub(crate) ssh_command: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(crate) enum Sought {
    /// A board that is not known yet, whatever the format of its ids.
    Board,
    /// The board of a store whose ids have this format. The store refuses one found in another, so
    /// nothing is to be made ready for that.
    BoundBoard(ObjectFormat),
    /// A place where none is yet, for one with ids of this format if that is given.
    Vacancy(Option<ObjectFormat>),
}

/// An address that answered, as a binding records it.
pub(crate) struct Found {
    pub(crate) remote: String,
    pub(crate) endpoint: String,
    pub(crate) object_format: ObjectFormat,
}

/// What a board has to say it is.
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

impl BoardManifestPolicy {
    pub(crate) fn of(binding: &BoardBinding) -> Self {
        Self::Pinned {
            kind: binding.kind.clone(),
            workspace: binding.workspace.clone(),
            prefix: binding.prefix.clone(),
        }
    }

    pub(crate) fn check(&self, manifest: &BoardManifest) -> Result<(), BoardManifestError> {
        match self {
            Self::Discover { expected_kind } => {
                manifest.validate_against(expected_kind, None, None)
            }
            Self::Pinned {
                kind,
                workspace,
                prefix,
            } => manifest.validate_against(kind, Some(workspace), Some(prefix)),
        }
    }
}

pub(crate) fn map_board_manifest_error(
    error: BoardManifestError,
    shown_ref: &str,
    url: &str,
) -> Error {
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

/// A board of a store that is only being set up.
pub(crate) struct StagedBoard<'a> {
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

/// What carries boards between machines. This is the only way to a `BoardRemote`.
pub(crate) trait Transport {
    /// Makes sure that there is a board at an address, or that there is none.
    fn find(
        &self,
        settings: &Settings,
        staged: &StagedBoardDir,
        address: &Address<'_>,
        sought: Sought,
    ) -> Result<Found, Error>;

    /// The board of a store that is not installed yet, or of none that will be.
    fn open_staged<'a>(&'a self, spec: StagedBoard<'a>)
    -> Result<Box<dyn BoardRemote + 'a>, Error>;

    /// The board that a store is bound to. Opened again under the same transport.lock, it still
    /// has what its `current` brought along: a rekey reads that under ws.lock.
    fn open<'a>(
        &'a self,
        transport_lock: &'a BoardTransportLock<'a>,
        direction: SyncDirection,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error>;

    /// Readies what an installed store keeps of a board for the address that it is to be bound to.
    fn adopt(
        &self,
        _store: &BoardStore,
        _found: &Found,
        _ssh_command: Option<&str>,
    ) -> Result<(), Error> {
        Ok(())
    }
}
