use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_core::state::KeySpace;
use beadroll_git::IoError;
use beadroll_store::ViewError;

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Store(#[from] beadroll_store::Error),
    #[error("{context}: {source}")]
    IoContext {
        context: &'static str,
        source: IoError,
    },
    #[error("{0}")]
    KeySpace(#[from] KeySpace),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    NotInitialized(String),
    #[error("{0}")]
    JournalFork(String),
    #[error("{0}")]
    AttemptFork(String),
    #[error("{0}")]
    ManifestMissing(String),
    #[error("{message}")]
    WorkspaceMismatch {
        message: String,
        found: Value,
        adopt_eligible: bool,
    },
    #[error("{0}")]
    FormatUnsupported(String),
    #[error("{0}")]
    RemoteDamaged(String),
    #[error("{0}")]
    RemoteUnreachable(String),
    #[error("{0}")]
    RemoteRefused(String),
    #[error("{0}")]
    SyncRepoDamaged(String),
    #[error("{0}")]
    SyncConflict(String),
    #[error("{0}")]
    GitError(String),
    #[error("{0}")]
    Unresolved(String),
    #[error("{0}")]
    InvalidAcceptedAttempt(String),
    #[error("{} injected by the {point} failpoint", .code.as_str())]
    Injected { code: Code, point: &'static str },
    /// Whatever kept the command from answering, which it does once it is repeated.
    #[error("the remote has accepted this command, but it could not be completed: {0}")]
    AfterAcceptance(#[source] Box<Error>),
    #[error("{source} ({hint})")]
    WithHint {
        #[source]
        source: Box<Error>,
        hint: String,
    },
}

pub(crate) const OWN_CHAIN: &str = "this machine's journal no longer forms one chain: the same machine \
                                    identity has written from two places. Give one of them a new identity.";

impl Error {
    pub(crate) fn interrupted(&self) -> bool {
        match self {
            Self::Store(beadroll_store::Error::Cancelled | beadroll_store::Error::Timeout) => true,
            Self::WithHint { source, .. } | Self::AfterAcceptance(source) => source.interrupted(),
            _ => false,
        }
    }

    pub fn code(&self) -> Code {
        match self {
            Error::Store(error) => error.code(),
            Error::IoContext { .. } => Code::Io,
            Error::KeySpace(error) => error.code(),
            Error::Validation(_) => Code::Validation,
            Error::NotInitialized(_) => Code::NotInitialized,
            Error::JournalFork(_) => Code::JournalFork,
            Error::AttemptFork(_) => Code::AttemptFork,
            Error::ManifestMissing(_) => Code::ManifestMissing,
            Error::WorkspaceMismatch { .. } => Code::WorkspaceMismatch,
            Error::FormatUnsupported(_) => Code::FormatUnsupported,
            Error::RemoteDamaged(_) => Code::RemoteDamaged,
            Error::RemoteUnreachable(_) => Code::RemoteUnreachable,
            Error::RemoteRefused(_) => Code::RemoteRefused,
            Error::SyncRepoDamaged(_) => Code::SyncRepoDamaged,
            Error::SyncConflict(_) => Code::SyncConflict,
            Error::GitError(_) => Code::GitError,
            Error::Unresolved(_) | Error::InvalidAcceptedAttempt(_) => Code::Unresolved,
            Error::Injected { code, .. } => *code,
            Error::WithHint { source, .. } | Error::AfterAcceptance(source) => source.code(),
        }
    }

    /// An interruption stays one.
    pub(crate) fn after_acceptance(self) -> Error {
        match self.interrupted() {
            true => self,
            false => Error::AfterAcceptance(Box::new(self)),
        }
    }

    pub(crate) fn injected(code: Code, point: &'static str) -> Error {
        Error::Injected { code, point }
    }

    pub fn io_context(context: &'static str, source: IoError) -> Error {
        Error::IoContext { context, source }
    }

    pub(crate) fn os_error(&self) -> Option<&str> {
        let io = match self {
            Error::IoContext { source: io, .. }
            | Error::Store(beadroll_store::Error::Io(io))
            | Error::Store(beadroll_store::Error::Git(beadroll_git::Error::Io(io))) => io,
            Error::WithHint { source, .. } | Error::AfterAcceptance(source) => {
                return source.os_error();
            }
            _ => return None,
        };
        io.errno.map(|_| io.strerror.as_str())
    }
}

impl From<beadroll_core::json::WriteError> for Error {
    fn from(error: beadroll_core::json::WriteError) -> Error {
        Error::Store(error.into())
    }
}

impl From<beadroll_git::Error> for Error {
    fn from(error: beadroll_git::Error) -> Error {
        Error::Store(error.into())
    }
}

impl From<beadroll_git::IoError> for Error {
    fn from(error: beadroll_git::IoError) -> Error {
        Error::Store(beadroll_store::Error::Io(error))
    }
}

impl From<ViewError> for Error {
    fn from(error: ViewError) -> Error {
        match error {
            ViewError::Store(error) => Error::Store(error),
            ViewError::KeySpace(error) => Error::KeySpace(error),
        }
    }
}
