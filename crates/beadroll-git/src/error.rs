use std::path::{Path, PathBuf};
use std::{fmt, io};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoError {
    pub errno: Option<i32>,
    pub strerror: String,
    pub path: Option<PathBuf>,
}

impl IoError {
    pub fn at(error: &io::Error, path: impl AsRef<Path>) -> IoError {
        IoError {
            path: Some(path.as_ref().to_path_buf()),
            ..IoError::bare(error)
        }
    }

    pub fn bare(error: &io::Error) -> IoError {
        IoError {
            errno: error.raw_os_error(),
            strerror: strerror(error),
            path: None,
        }
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{}: {}", self.strerror, path.display()),
            None => f.write_str(&self.strerror),
        }
    }
}

impl std::error::Error for IoError {}

pub fn strerror(error: &io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .map_or_else(|| text.clone(), str::to_owned),
        None => text,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("operation cancelled")]
    Cancelled,
    #[error("operation deadline expired")]
    DeadlineExceeded,
    #[error("git {command} gave no answer within {seconds}s")]
    Timeout { command: String, seconds: String },
    #[error("git {command}: {said}")]
    Failed { command: String, said: String },
    #[error("{0}")]
    Io(IoError),
    #[error("GIT_CONFIG_COUNT is {0:?}, not a number of configuration settings")]
    ConfigCount(String),
}

impl From<rustix::io::Errno> for Error {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(IoError::bare(&error.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_os_error_reads_as_its_strerror_and_its_path() {
        let error = io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(
            IoError::bare(&error).to_string(),
            "No such file or directory"
        );
        let at = IoError::at(&error, std::path::Path::new("/s/meta.json"));
        assert_eq!(at.to_string(), "No such file or directory: /s/meta.json");
    }
}
