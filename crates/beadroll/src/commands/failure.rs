use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::{Code, RetryPolicy};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::{Rename, State};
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExitKind {
    #[default]
    Standard,
    Interrupted,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FailureMeta {
    pub(crate) details: Option<Value>,
    pub(crate) retryable: Option<Retryability>,
    pub(crate) hint: Option<String>,
    pub(crate) exit_kind: ExitKind,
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
                "run `bead sync` (with the same `--remote` if one was passed) to settle pending \
                 ownership attempts",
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

    /// The command was accepted, but whatever it did may have been undone since. To send it again
    /// could then do it a second time, so that is only for whoever wants that.
    fn after_acceptance(self) -> Failure {
        const ACCEPTED: &str =
            "the remote has accepted this command, but it could not be completed";
        let spec = self.code.spec();
        let is_sent_again = spec.retryability == RetryPolicy::Always;
        let first = match (self.hint(), self.code) {
            (_, Code::SyncRepoDamaged) => {
                "delete the sync.git directory (nothing in it is the sole copy)"
            }
            (Some(hint), _) => hint,
            (None, Code::Io) => "check path permissions or sandbox write rules for the named path",
            (None, _) if is_sent_again => "run `bead sync` once the remote answers",
            (None, _) => spec.default_hint,
        };
        let hint = format!(
            "{first}; then see with `bead claims` or `bead show` what stands now, and repeat this \
             command only if it should be done again"
        );
        let raw = self.raw.as_ref().map(|raw| {
            let context = format!("{ACCEPTED}: ").into_bytes();
            [context, raw.clone()].concat()
        });
        let message = format!("{ACCEPTED}: {}", self.message);
        let failure = Failure {
            message,
            raw,
            ..self
        }
        .with_hint(hint);
        match is_sent_again {
            true => failure.with_retryable(Retryability::NotRetryable),
            false => failure,
        }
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

    pub(crate) fn with_exit_kind(mut self, exit_kind: ExitKind) -> Failure {
        self.meta.get_or_insert_with(Default::default).exit_kind = exit_kind;
        self
    }

    pub(crate) fn exit_kind(&self) -> ExitKind {
        self.meta
            .as_deref()
            .map_or(ExitKind::Standard, |m| m.exit_kind)
    }

    pub(super) fn take_details(&mut self) -> Option<Value> {
        self.meta.as_mut().and_then(|meta| meta.details.take())
    }

    pub(crate) fn details(&self) -> Option<&Value> {
        self.meta.as_deref().and_then(|m| m.details.as_ref())
    }

    pub(crate) fn retryable(&self) -> Option<Retryability> {
        self.meta.as_deref().and_then(|m| m.retryable)
    }

    pub(crate) fn is_retryable(&self) -> bool {
        match self.retryable() {
            Some(Retryability::Retryable) => true,
            Some(Retryability::NotRetryable) => false,
            None => self.code.spec().retryability == RetryPolicy::Always,
        }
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

pub(crate) fn issue_not_found(key: &[u8]) -> Failure {
    let mut message = b"Issue not found: ".to_vec();
    message.extend_from_slice(key);
    Failure::bytes(Code::IssueNotFound, message)
}

pub(crate) fn issue_not_found_in(st: &State, key: &str) -> Failure {
    let failure = issue_not_found(key.as_bytes()).with_retryable(Retryability::NotRetryable);
    let prefixed = format!("{}-{key}", st.key_prefix());
    let mut renamed: BTreeMap<EventId, &Rename> = BTreeMap::new();
    for rename in st.renames() {
        if rename.from == key || rename.from == prefixed {
            renamed.insert(rename.uid, rename);
        }
    }
    match renamed.len() {
        0 => {}
        1 => {
            if let Some(rename) = renamed.into_values().next() {
                let uid_str = rename.uid.to_string();
                let current = st.key_of(&uid_str);
                let details = Fields::new()
                    .with("requested", key)
                    .with("renamed_to", current)
                    .with("uid", uid_str.as_str())
                    .with("replica", rename.replica.as_str())
                    .into_value();
                return failure.with_details(details).with_hint(format!(
                    "key {key} was renumbered to {current} during sync; use {current} or --by-uid \
                     {uid_str}"
                ));
            }
        }
        _ => {
            let mut candidates: Vec<(String, String, &str)> = renamed
                .into_values()
                .map(|rename| {
                    let uid_str = rename.uid.to_string();
                    let current = st
                        .issue(rename.uid)
                        .map_or_else(|| uid_str.clone(), |issue| issue.key().to_owned());
                    (current, uid_str, rename.replica.as_str())
                })
                .collect();
            candidates.sort();
            let ids: Vec<&str> = candidates.iter().map(|(id, _, _)| id.as_str()).collect();
            let hint = format!(
                "key {key} was renumbered on multiple machines during sync ({}); inspect \
                 `details.candidates` and use the intended ID or --by-uid",
                ids.join(", ")
            );
            let entries: Vec<Value> = candidates
                .into_iter()
                .map(|(id, uid, replica)| {
                    Fields::new()
                        .with("id", id)
                        .with("uid", uid)
                        .with("replica", replica)
                        .into_value()
                })
                .collect();
            let details = Fields::new()
                .with("requested", key)
                .with("candidates", entries)
                .into_value();
            return failure.with_details(details).with_hint(hint);
        }
    }
    let lower = key.to_ascii_lowercase();
    let mut suggestions: Vec<String> = st
        .keys()
        .keys()
        .filter(|candidate| {
            let cand = candidate.to_ascii_lowercase();
            cand.starts_with(&lower) || cand.ends_with(&lower)
        })
        .take(3)
        .cloned()
        .collect();
    suggestions.sort();
    if !suggestions.is_empty() {
        let details = Fields::new()
            .with("requested", key)
            .with("suggestions", suggestions)
            .into_value();
        return failure.with_details(details);
    }
    failure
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
            beadroll_sync::Error::AfterAcceptance(source) => {
                Failure::from(*source).after_acceptance()
            }
            beadroll_sync::Error::WithHint { source, hint } => {
                Failure::from(*source).with_hint(hint)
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
                    // It has been made again once already.
                    beadroll_sync::Error::SyncRepoDamaged(_) => {
                        Failure::new(code, error.to_string()).with_hint(code.spec().default_hint)
                    }
                    _ => Failure::new(code, error.to_string()),
                }
            }
        }
    }
}

impl From<beadroll_store::Error> for Failure {
    fn from(error: beadroll_store::Error) -> Failure {
        match &error {
            beadroll_store::Error::HeadlessBoardWrite => {
                Failure::new(error.code(), error.to_string()).with_hint(
                    "Without a terminal, bead ignores configured human handles to avoid posting \
                     as someone else. Pass --as HANDLE or set BEAD_ACTOR=HANDLE.",
                )
            }
            beadroll_store::Error::Cancelled
            | beadroll_store::Error::Git(beadroll_git::Error::Cancelled) => {
                Failure::new(error.code(), error.to_string())
                    .with_retryable(Retryability::NotRetryable)
                    .with_hint("interrupted; rerun the command")
                    .with_exit_kind(ExitKind::Interrupted)
            }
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
            beadroll_git::Error::Cancelled => {
                Failure::new(beadroll_store::git_code(&error), error.to_string())
                    .with_retryable(Retryability::NotRetryable)
                    .with_hint("interrupted; rerun the command")
                    .with_exit_kind(ExitKind::Interrupted)
            }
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
