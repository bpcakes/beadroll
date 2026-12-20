mod spec;

use std::fmt;

pub use spec::{CodeSpec, ErrorGroup, RetryPolicy};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Code {
    AlreadyClaimed,
    AmbiguousId,
    AmbiguousTarget,
    AttemptFork,
    ClaimedByOther,
    Config,
    Cycle,
    ExpectationMismatch,
    FormatUnsupported,
    GitError,
    Identity,
    InvalidChannel,
    Io,
    IssueNotFound,
    JournalFork,
    KeySpace,
    ManifestMissing,
    MessageNotFound,
    NotInitialized,
    NotJoined,
    NotOwner,
    NoRemote,
    NoWorkspace,
    RemoteDamaged,
    RemoteRefused,
    RemoteUnreachable,
    StatusConflict,
    SyncConflict,
    SyncRepoDamaged,
    ThreadNotFound,
    Timeout,
    Unpublished,
    Unresolved,
    Usage,
    Validation,
    WorkspaceMismatch,
}

impl Code {
    pub const ALL: [Code; 36] = [
        Code::AlreadyClaimed,
        Code::AmbiguousId,
        Code::AmbiguousTarget,
        Code::AttemptFork,
        Code::ClaimedByOther,
        Code::Config,
        Code::Cycle,
        Code::ExpectationMismatch,
        Code::FormatUnsupported,
        Code::GitError,
        Code::Identity,
        Code::InvalidChannel,
        Code::Io,
        Code::IssueNotFound,
        Code::JournalFork,
        Code::KeySpace,
        Code::ManifestMissing,
        Code::MessageNotFound,
        Code::NotInitialized,
        Code::NotJoined,
        Code::NotOwner,
        Code::NoRemote,
        Code::NoWorkspace,
        Code::RemoteDamaged,
        Code::RemoteRefused,
        Code::RemoteUnreachable,
        Code::StatusConflict,
        Code::SyncConflict,
        Code::SyncRepoDamaged,
        Code::ThreadNotFound,
        Code::Timeout,
        Code::Unpublished,
        Code::Unresolved,
        Code::Usage,
        Code::Validation,
        Code::WorkspaceMismatch,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Code::AlreadyClaimed => "ALREADY_CLAIMED",
            Code::AmbiguousId => "AMBIGUOUS_ID",
            Code::AmbiguousTarget => "AMBIGUOUS_TARGET",
            Code::AttemptFork => "ATTEMPT_FORK",
            Code::ClaimedByOther => "CLAIMED_BY_OTHER",
            Code::Config => "CONFIG",
            Code::Cycle => "CYCLE",
            Code::ExpectationMismatch => "EXPECTATION_MISMATCH",
            Code::FormatUnsupported => "FORMAT_UNSUPPORTED",
            Code::GitError => "GIT_ERROR",
            Code::Identity => "IDENTITY",
            Code::InvalidChannel => "INVALID_CHANNEL",
            Code::Io => "IO",
            Code::IssueNotFound => "ISSUE_NOT_FOUND",
            Code::JournalFork => "JOURNAL_FORK",
            Code::KeySpace => "KEY_SPACE",
            Code::ManifestMissing => "MANIFEST_MISSING",
            Code::MessageNotFound => "MESSAGE_NOT_FOUND",
            Code::NoRemote => "NO_REMOTE",
            Code::NoWorkspace => "NO_WORKSPACE",
            Code::NotInitialized => "NOT_INITIALIZED",
            Code::NotJoined => "NOT_JOINED",
            Code::NotOwner => "NOT_OWNER",
            Code::RemoteDamaged => "REMOTE_DAMAGED",
            Code::RemoteRefused => "REMOTE_REFUSED",
            Code::RemoteUnreachable => "REMOTE_UNREACHABLE",
            Code::StatusConflict => "STATUS_CONFLICT",
            Code::SyncConflict => "SYNC_CONFLICT",
            Code::SyncRepoDamaged => "SYNC_REPO_DAMAGED",
            Code::ThreadNotFound => "THREAD_NOT_FOUND",
            Code::Timeout => "TIMEOUT",
            Code::Unpublished => "UNPUBLISHED",
            Code::Unresolved => "UNRESOLVED",
            Code::Usage => "USAGE",
            Code::Validation => "VALIDATION",
            Code::WorkspaceMismatch => "WORKSPACE_MISMATCH",
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl crate::state::KeySpace {
    pub fn code(&self) -> Code {
        Code::KeySpace
    }
}

impl crate::key::MintError {
    pub fn code(&self) -> Code {
        match self {
            crate::key::MintError::KeySpace => Code::KeySpace,
            crate::key::MintError::NumberTooLong(_) => Code::Validation,
        }
    }
}

impl crate::import::ImportError {
    pub fn code(&self) -> Code {
        Code::Validation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_in_wire_order() {
        let names: Vec<&str> = Code::ALL.iter().map(|code| code.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
    }

    #[test]
    fn every_code_spec_is_self_consistent_and_covers_every_error_group() {
        let mut seen_groups = std::collections::BTreeSet::new();
        for code in Code::ALL {
            let spec = code.spec();
            assert_eq!(spec.code, code);
            assert!(!spec.description.is_empty(), "{code}");
            assert!(!spec.default_hint.is_empty(), "{code}");
            if spec.group == ErrorGroup::Retryable {
                assert_eq!(spec.retryability, RetryPolicy::Always, "{code}");
                assert!(!spec.human_required, "{code}");
            }
            if spec.group == ErrorGroup::StopAndAsk {
                assert_eq!(spec.retryability, RetryPolicy::Never, "{code}");
                assert!(spec.human_required, "{code}");
            }
            seen_groups.insert(spec.group);
        }
        assert_eq!(seen_groups.len(), ErrorGroup::ALL.len());
    }
}
