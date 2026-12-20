use beadroll_core::code::Code;
use beadroll_git::IoError;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("operation cancelled")]
    Cancelled,
    #[error("operation deadline expired")]
    Timeout,
    #[error("{0}")]
    Config(String),
    #[error(
        "headless human board writes require --as HANDLE, --actor HANDLE, BEAD_ACTOR, or BEAD_AGENT"
    )]
    HeadlessBoardWrite,
    #[error("{0}")]
    Io(IoError),
    #[error("{0}")]
    Identity(String),
    #[error("{0}")]
    NoWorkspace(String),
    #[error("{0}")]
    NotJoined(String),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Git(#[source] beadroll_git::Error),
}

impl From<beadroll_git::Error> for Error {
    fn from(error: beadroll_git::Error) -> Self {
        match error {
            beadroll_git::Error::Cancelled => Self::Cancelled,
            beadroll_git::Error::DeadlineExceeded => Self::Timeout,
            other => Self::Git(other),
        }
    }
}

impl From<beadroll_git::EndpointError> for Error {
    fn from(error: beadroll_git::EndpointError) -> Self {
        match error {
            beadroll_git::EndpointError::Rejected(message) => Self::Config(message),
            beadroll_git::EndpointError::Git(error) => Self::from(error),
        }
    }
}

impl From<beadroll_core::json::WriteError> for Error {
    fn from(error: beadroll_core::json::WriteError) -> Error {
        Error::Validation(error.to_string())
    }
}

impl Error {
    pub fn code(&self) -> Code {
        match self {
            Error::Cancelled => Code::GitError,
            Error::Timeout => Code::Timeout,
            Error::Config(_) | Error::HeadlessBoardWrite => Code::Config,
            Error::Io(_) => Code::Io,
            Error::Identity(_) => Code::Identity,
            Error::NoWorkspace(_) => Code::NoWorkspace,
            Error::NotJoined(_) => Code::NotJoined,
            Error::Validation(_) => Code::Validation,
            Error::Git(error) => git_code(error),
        }
    }

    pub fn io_message(message: impl Into<String>) -> Error {
        Error::Io(IoError {
            errno: None,
            strerror: message.into(),
            path: None,
        })
    }
}

pub fn git_code(error: &beadroll_git::Error) -> Code {
    match error {
        beadroll_git::Error::Timeout { .. } => Code::RemoteUnreachable,
        beadroll_git::Error::DeadlineExceeded => Code::Timeout,
        beadroll_git::Error::Cancelled | beadroll_git::Error::Failed { .. } => Code::GitError,
        beadroll_git::Error::Io(_) => Code::Io,
        beadroll_git::Error::ConfigCount(_) => Code::Config,
    }
}

impl From<IoError> for Error {
    fn from(error: IoError) -> Error {
        Error::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::Code;
    use beadroll_core::json::{Format, Value, write};

    use super::Error;

    fn store_variants(error: &Error) {
        match error {
            Error::Cancelled
            | Error::Timeout
            | Error::Config(_)
            | Error::HeadlessBoardWrite
            | Error::Io(_)
            | Error::Identity(_)
            | Error::NoWorkspace(_)
            | Error::NotJoined(_)
            | Error::Validation(_)
            | Error::Git(_) => {}
        }
    }

    #[test]
    fn a_value_that_cannot_be_written_is_a_validation_error() {
        let unwritable = Value::Float(f64::NAN);
        let error: Error = write(&unwritable, Format::COMPACT).unwrap_err().into();
        store_variants(&error);
        assert_eq!(error.code(), Code::Validation, "{error}");
    }

    #[test]
    fn only_a_transport_timeout_is_remote_unavailability() {
        use beadroll_git::Error as GitError;
        for (git, expected) in [
            (GitError::Cancelled, Error::Cancelled),
            (GitError::DeadlineExceeded, Error::Timeout),
        ] {
            assert_ne!(super::git_code(&git), Code::RemoteUnreachable);
            assert_eq!(Error::from(git), expected);
            assert_ne!(expected.code(), Code::RemoteUnreachable);
        }
        let transport = GitError::Timeout {
            command: "fetch".into(),
            seconds: "2".into(),
        };
        assert_eq!(Error::from(transport).code(), Code::RemoteUnreachable);
    }

    #[test]
    fn timeout_and_not_joined_map_to_dedicated_codes() {
        use beadroll_git::Error as GitError;
        assert_eq!(Error::Timeout.code(), Code::Timeout);
        assert_eq!(super::git_code(&GitError::DeadlineExceeded), Code::Timeout);
        assert_eq!(Error::NotJoined("missing".into()).code(), Code::NotJoined);
    }
}
