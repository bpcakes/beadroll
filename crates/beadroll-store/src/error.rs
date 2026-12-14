use beadroll_core::code::Code;
use beadroll_git::IoError;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Io(IoError),
    #[error("{0}")]
    Identity(String),
    #[error("{0}")]
    NoWorkspace(String),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Git(#[from] beadroll_git::Error),
}

impl From<beadroll_core::json::WriteError> for Error {
    fn from(error: beadroll_core::json::WriteError) -> Error {
        Error::Validation(error.to_string())
    }
}

impl Error {
    pub fn code(&self) -> Code {
        match self {
            Error::Config(_) => Code::Config,
            Error::Io(_) => Code::Io,
            Error::Identity(_) => Code::Identity,
            Error::NoWorkspace(_) => Code::NoWorkspace,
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
        beadroll_git::Error::Failed { .. } => Code::GitError,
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

    fn six_store_variants(error: &Error) {
        match error {
            Error::Config(_)
            | Error::Io(_)
            | Error::Identity(_)
            | Error::NoWorkspace(_)
            | Error::Validation(_)
            | Error::Git(_) => {}
        }
    }

    #[test]
    fn a_value_that_cannot_be_written_is_a_validation_error() {
        let unwritable = Value::Float(f64::NAN);
        let error: Error = write(&unwritable, Format::COMPACT).unwrap_err().into();
        six_store_variants(&error);
        assert_eq!(error.code(), Code::Validation, "{error}");
    }
}
