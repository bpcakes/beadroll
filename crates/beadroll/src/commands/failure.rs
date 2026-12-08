use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_core::text::printed_text;
use beadroll_store::ViewError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retryability {
    Retryable,
    NotRetryable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnresolvedKind {
    PendingSync,
    CorruptAttempt,
    TargetsMismatch,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FailureMeta {
    pub(crate) details: Option<Value>,
    pub(crate) retryable: Option<Retryability>,
    pub(crate) hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Failure {
    pub(crate) code: Code,
    pub(crate) message: String,
    pub(crate) raw: Option<Vec<u8>>,
    pub(crate) after: Option<String>,
    pub(crate) meta: Option<Box<FailureMeta>>,
}

impl Failure {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
            raw: None,
            after: None,
            meta: None,
        }
    }

    pub(crate) fn unresolved(kind: UnresolvedKind, message: impl Into<String>) -> Failure {
        let (retryable, hint) = match kind {
            UnresolvedKind::PendingSync => (
                Retryability::Retryable,
                "run `bead sync` to settle pending ownership attempts",
            ),
            UnresolvedKind::CorruptAttempt => (
                Retryability::NotRetryable,
                "inspect the damaged or incompatible accepted attempt file; retrying `bead sync` \
                 will not repair it",
            ),
            UnresolvedKind::TargetsMismatch => (
                Retryability::NotRetryable,
                "run `bead claims` to see which issues you hold",
            ),
        };
        Failure::new(Code::Unresolved, message)
            .with_retryable(retryable)
            .with_hint(hint)
    }

    pub(crate) fn with_details(mut self, details: Value) -> Failure {
        self.meta.get_or_insert_with(Default::default).details = Some(details);
        self
    }

    pub(crate) fn with_hint(mut self, hint: impl Into<String>) -> Failure {
        self.meta.get_or_insert_with(Default::default).hint = Some(hint.into());
        self
    }

    pub(crate) fn with_retryable(mut self, retryable: Retryability) -> Failure {
        self.meta.get_or_insert_with(Default::default).retryable = Some(retryable);
        self
    }

    pub(crate) fn details(&self) -> Option<&Value> {
        self.meta.as_deref().and_then(|m| m.details.as_ref())
    }

    pub(crate) fn retryable(&self) -> Option<Retryability> {
        self.meta.as_deref().and_then(|m| m.retryable)
    }

    pub(crate) fn hint(&self) -> Option<&str> {
        self.meta.as_deref().and_then(|m| m.hint.as_deref())
    }

    pub(crate) fn usage(message: impl Into<Vec<u8>>, after: impl Into<String>) -> Failure {
        let after: String = after.into();
        Failure {
            after: Some(after).filter(|after| !after.is_empty()),
            ..Failure::bytes(Code::Usage, message.into())
        }
    }

    pub(crate) fn bytes(code: Code, raw: Vec<u8>) -> Failure {
        match String::from_utf8(raw) {
            Ok(message) => Failure::new(code, message),
            Err(error) => Failure {
                code,
                message: String::from_utf8_lossy(error.as_bytes()).into_owned(),
                raw: Some(error.into_bytes()),
                after: None,
                meta: None,
            },
        }
    }

    pub(crate) fn printed(&self) -> String {
        match &self.raw {
            Some(raw) => printed_text(raw),
            None => self.message.clone(),
        }
    }
}

fn os_failure(context: Option<&str>, error: &beadroll_git::IoError) -> Failure {
    let prefix = match context {
        Some(context) => format!("{context}: {}", error.strerror),
        None => error.strerror.clone(),
    };
    match &error.path {
        Some(path) => {
            let mut raw = format!("{prefix}: ").into_bytes();
            raw.extend_from_slice(path.as_os_str().as_bytes());
            Failure::bytes(Code::Io, raw)
        }
        None => Failure::new(Code::Io, prefix),
    }
}

impl From<beadroll_sync::Error> for Failure {
    fn from(error: beadroll_sync::Error) -> Failure {
        match error {
            beadroll_sync::Error::Store(error) => error.into(),
            beadroll_sync::Error::IoContext { context, source } => {
                os_failure(Some(context), &source)
            }
            error => {
                let code = error.code();
                match &error {
                    beadroll_sync::Error::InvalidAcceptedAttempt(_) => {
                        Failure::unresolved(UnresolvedKind::CorruptAttempt, error.to_string())
                    }
                    beadroll_sync::Error::Unresolved(_)
                    | beadroll_sync::Error::Injected {
                        code: Code::Unresolved,
                        ..
                    } => Failure::unresolved(UnresolvedKind::PendingSync, error.to_string()),
                    _ => {
                        let mut failure = Failure::new(code, error.to_string());
                        match code {
                            Code::RemoteUnreachable => {
                                failure =
                                    failure.with_retryable(Retryability::Retryable).with_hint(
                                        "retry when the remote is reachable, or use --offline for \
                                     local writes",
                                    );
                            }
                            Code::SyncConflict => {
                                failure =
                                    failure.with_retryable(Retryability::Retryable).with_hint(
                                        "the remote ref moved concurrently; retry the command",
                                    );
                            }
                            _ => {}
                        }
                        failure
                    }
                }
            }
        }
    }
}

impl From<beadroll_store::Error> for Failure {
    fn from(error: beadroll_store::Error) -> Failure {
        match &error {
            beadroll_store::Error::Io(io)
            | beadroll_store::Error::Git(beadroll_git::Error::Io(io)) => os_failure(None, io),
            _ => Failure::new(error.code(), error.to_string()),
        }
    }
}

impl From<beadroll_core::json::WriteError> for Failure {
    fn from(error: beadroll_core::json::WriteError) -> Failure {
        beadroll_store::Error::from(error).into()
    }
}

impl From<beadroll_git::Error> for Failure {
    fn from(error: beadroll_git::Error) -> Failure {
        match &error {
            beadroll_git::Error::Io(io) => os_failure(None, io),
            _ => Failure::new(beadroll_store::git_code(&error), error.to_string()),
        }
    }
}

impl From<beadroll_git::IoError> for Failure {
    fn from(error: beadroll_git::IoError) -> Failure {
        os_failure(None, &error)
    }
}

impl From<ViewError> for Failure {
    fn from(error: ViewError) -> Failure {
        match error {
            ViewError::Store(error) => error.into(),
            ViewError::KeySpace(error) => Failure::new(error.code(), error.to_string()),
        }
    }
}

impl From<beadroll_core::key::MintError> for Failure {
    fn from(error: beadroll_core::key::MintError) -> Failure {
        Failure::new(error.code(), error.to_string())
    }
}

impl From<beadroll_core::state::MissingTexts> for Failure {
    fn from(error: beadroll_core::state::MissingTexts) -> Self {
        Self::new(error.code(), error.to_string())
    }
}

impl From<beadroll_core::import::ImportError> for Failure {
    fn from(error: beadroll_core::import::ImportError) -> Failure {
        Failure::new(error.code(), error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::PathBuf;

    use beadroll_core::code::Code;
    use beadroll_git::IoError;

    use super::Failure;

    #[test]
    fn os_failure_renders_non_utf8_io_error_path_bytes_as_question_marks() {
        let io = IoError {
            errno: Some(13),
            strerror: "Permission denied".into(),
            path: Some(PathBuf::from(OsStr::from_bytes(b"/work/\xff/checkout"))),
        };
        for failure in [
            Failure::from(beadroll_sync::Error::from(io.clone())),
            Failure::from(beadroll_git::Error::Io(io.clone())),
            Failure::from(beadroll_sync::Error::from(beadroll_git::Error::Io(
                io.clone(),
            ))),
        ] {
            assert_eq!(failure.code, Code::Io);
            assert_eq!(failure.printed(), "Permission denied: /work/?/checkout");
        }
        let contextual = Failure::from(beadroll_sync::Error::io_context(
            "cannot start journal preparation",
            io,
        ));
        assert_eq!(contextual.code, Code::Io);
        assert_eq!(
            contextual.printed(),
            "cannot start journal preparation: Permission denied: /work/?/checkout"
        );
    }
}
