use super::Code;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryPolicy {
    Always,
    Never,
    PerError,
}

impl RetryPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            RetryPolicy::Always => "always",
            RetryPolicy::Never => "never",
            RetryPolicy::PerError => "conditional",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorGroup {
    Retryable,
    Sync,
    Unresolved,
    Ownership,
    InputAndEnv,
    StopAndAsk,
}

impl ErrorGroup {
    pub const ALL: [ErrorGroup; 6] = [
        ErrorGroup::Retryable,
        ErrorGroup::Sync,
        ErrorGroup::Unresolved,
        ErrorGroup::Ownership,
        ErrorGroup::InputAndEnv,
        ErrorGroup::StopAndAsk,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            ErrorGroup::Retryable => "Retryable",
            ErrorGroup::Sync => "Sync",
            ErrorGroup::Unresolved => "Unresolved",
            ErrorGroup::Ownership => "Ownership",
            ErrorGroup::InputAndEnv => "Input & env",
            ErrorGroup::StopAndAsk => "Stop & ask",
        }
    }

    pub const fn guidance(self) -> &'static str {
        match self {
            ErrorGroup::Retryable => "nothing is lost; retry the same command.",
            ErrorGroup::Sync => {
                "check the error's retryable flag and hint. Retry only if retryable is true. \
                 Repeating an accepted command can apply it twice."
            }
            ErrorGroup::Unresolved => {
                "check retryable and hint (`bead sync` when retryable; otherwise follow hint, \
                 e.g. `bead claims` or inspect the damaged attempt file)."
            }
            ErrorGroup::Ownership => {
                "pick another issue, check `bead claims`, or settle with `bead resolve ID`."
            }
            ErrorGroup::InputAndEnv => {
                "follow the message and hint (for SYNC_REPO_DAMAGED, delete sync.git and retry)."
            }
            ErrorGroup::StopAndAsk => "report to a human; retrying will not help.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeSpec {
    pub code: Code,
    pub retryability: RetryPolicy,
    pub human_required: bool,
    pub group: ErrorGroup,
    pub prime_order: u8,
    pub description: &'static str,
    pub default_hint: &'static str,
}

impl CodeSpec {
    pub const fn retryable_by_default(self) -> bool {
        matches!(self.retryability, RetryPolicy::Always) || matches!(self.group, ErrorGroup::Sync)
    }

    pub const fn recovery(self) -> &'static str {
        match self.group {
            ErrorGroup::Sync => self.group.guidance(),
            _ => self.default_hint,
        }
    }
}

const REPORT_TO_HUMAN: &str = "report to a human; retrying will not help";

const fn sync_error(
    code: Code,
    prime_order: u8,
    description: &'static str,
    default_hint: &'static str,
) -> CodeSpec {
    CodeSpec {
        code,
        retryability: RetryPolicy::PerError,
        human_required: false,
        group: ErrorGroup::Sync,
        prime_order,
        description,
        default_hint,
    }
}

const fn ownership(
    code: Code,
    retryability: RetryPolicy,
    prime_order: u8,
    description: &'static str,
    default_hint: &'static str,
) -> CodeSpec {
    CodeSpec {
        code,
        retryability,
        human_required: false,
        group: ErrorGroup::Ownership,
        prime_order,
        description,
        default_hint,
    }
}

const fn input_and_env(
    code: Code,
    prime_order: u8,
    description: &'static str,
    default_hint: &'static str,
) -> CodeSpec {
    CodeSpec {
        code,
        retryability: RetryPolicy::Never,
        human_required: false,
        group: ErrorGroup::InputAndEnv,
        prime_order,
        description,
        default_hint,
    }
}

const fn stop_and_ask(
    code: Code,
    prime_order: u8,
    description: &'static str,
    default_hint: &'static str,
) -> CodeSpec {
    CodeSpec {
        code,
        retryability: RetryPolicy::Never,
        human_required: true,
        group: ErrorGroup::StopAndAsk,
        prime_order,
        description,
        default_hint,
    }
}

const ALREADY_CLAIMED: CodeSpec = ownership(
    Code::AlreadyClaimed,
    RetryPolicy::PerError,
    0,
    "the issue is already claimed by another owner, or claim --next lost all contention attempts",
    "pick another issue with `bead claim --next`, or `bead takeover ID -r \"...\"` if continuing \
     your own earlier session (if `claim --next` hit contention, check `retryable` and run it \
     again)",
);
const CLAIMED_BY_OTHER: CodeSpec = ownership(
    Code::ClaimedByOther,
    RetryPolicy::Never,
    1,
    "the issue is claimed by another owner",
    "inspect `bead claims`, then use `bead takeover` or `--force` only after verifying",
);
const NOT_OWNER: CodeSpec = ownership(
    Code::NotOwner,
    RetryPolicy::Never,
    2,
    "you do not hold the active claim on this issue",
    "inspect `bead claims` or `bead show ID`",
);
const STATUS_CONFLICT: CodeSpec = ownership(
    Code::StatusConflict,
    RetryPolicy::Never,
    3,
    "two machines set different statuses concurrently",
    "inspect with `bead conflicts` or `bead show ID` and settle with `bead resolve ID`",
);
const REMOTE_UNREACHABLE: CodeSpec = sync_error(
    Code::RemoteUnreachable,
    0,
    "the coordination remote could not be reached",
    "nothing is lost; retry the same command once online",
);
const SYNC_CONFLICT: CodeSpec = sync_error(
    Code::SyncConflict,
    1,
    "the remote ref moved concurrently across all retry rounds",
    "retry the command",
);
const TIMEOUT: CodeSpec = CodeSpec {
    code: Code::Timeout,
    retryability: RetryPolicy::Always,
    human_required: false,
    group: ErrorGroup::Retryable,
    prime_order: 0,
    description: "the operation timed out before completing",
    default_hint: "nothing is lost; retry the same command or raise --timeout",
};
const UNRESOLVED: CodeSpec = CodeSpec {
    code: Code::Unresolved,
    retryability: RetryPolicy::PerError,
    human_required: false,
    group: ErrorGroup::Unresolved,
    prime_order: 0,
    description: "an ownership attempt awaits remote confirmation, its accepted attempt file is \
                  damaged/incompatible, or its targets cannot be matched after sync",
    default_hint: "inspect the error's retryable and hint fields: run `bead sync` (with the same \
                   `--remote` if one was passed) when retryable is true; when retryable is \
                   false, follow hint (`bead claims` to see what you hold, or inspect the \
                   damaged accepted attempt file)",
};
const USAGE: CodeSpec = input_and_env(
    Code::Usage,
    0,
    "invalid command-line usage",
    "see `bead help COMMAND` or `bead schema --json`",
);
const VALIDATION: CodeSpec = input_and_env(
    Code::Validation,
    1,
    "an argument or state precondition failed validation",
    "fix the input per the error message",
);
const ISSUE_NOT_FOUND: CodeSpec = input_and_env(
    Code::IssueNotFound,
    2,
    "no issue matches the requested key or UID",
    "check `details.renamed_to`, `details.candidates`, or `details.suggestions`, or list issues with \
     `bead list`",
);
const CYCLE: CodeSpec = input_and_env(
    Code::Cycle,
    3,
    "the requested dependency would create a cycle",
    "inspect dependencies with `bead show ID` or `bead dep list ID` and adjust them",
);
const NO_WORKSPACE: CodeSpec = input_and_env(
    Code::NoWorkspace,
    4,
    "not inside a git checkout and BEAD_WORKSPACE is not set",
    "run bead from a git checkout or set BEAD_WORKSPACE",
);
const NOT_INITIALIZED: CodeSpec = input_and_env(
    Code::NotInitialized,
    5,
    "no tracker exists here yet",
    "run `bead sync` to join a published tracker, or `bead init` to start one",
);
const NO_REMOTE: CodeSpec = input_and_env(
    Code::NoRemote,
    6,
    "this tracker has no coordination remote",
    "pass `--remote NAME_OR_URL` or keep using it locally",
);
const WORKSPACE_MISMATCH: CodeSpec = input_and_env(
    Code::WorkspaceMismatch,
    7,
    "the published tracker belongs to a different workspace ID",
    "verify the remote belongs to this repository; if so, set BEAD_WORKSPACE as named in the \
     error message",
);
const EXPECTATION_MISMATCH: CodeSpec = input_and_env(
    Code::ExpectationMismatch,
    8,
    "the confirmed owner, coordination remote or ref differs from the expected value",
    "verify the owner with `bead claims` or the remote and ref with `bead info` or `bead snapshot`",
);
const GIT_ERROR: CodeSpec = input_and_env(
    Code::GitError,
    9,
    "a git subprocess failed",
    "inspect the quoted git error message",
);
const IO: CodeSpec = input_and_env(
    Code::Io,
    10,
    "the store or a file could not be read or written",
    "check path permissions or sandbox write rules for the named path, and inspect state before \
     retrying",
);
const SYNC_REPO_DAMAGED: CodeSpec = input_and_env(
    Code::SyncRepoDamaged,
    11,
    "this machine's disposable sync.git cache is damaged after a rebuild",
    "delete the sync.git directory (nothing in it is the sole copy) and retry",
);
const AMBIGUOUS_ID: CodeSpec = input_and_env(
    Code::AmbiguousId,
    12,
    "more than one board thread or message matches the given short ID prefix",
    "pass a longer ID prefix or full UUID",
);
const AMBIGUOUS_TARGET: CodeSpec = input_and_env(
    Code::AmbiguousTarget,
    13,
    "the target matches both a board thread ID and a channel name",
    "pass --thread ID or --channel CH to disambiguate",
);
const INVALID_CHANNEL: CodeSpec = input_and_env(
    Code::InvalidChannel,
    14,
    "the channel name does not match the board channel grammar",
    "use lowercase letters, digits, dots, underscores, hyphens, and '/' segments (no leading '#')",
);
const MESSAGE_NOT_FOUND: CodeSpec = input_and_env(
    Code::MessageNotFound,
    15,
    "no board message matches the requested ID",
    "inspect the thread with `bead board read` to verify the message ID",
);
const NOT_JOINED: CodeSpec = input_and_env(
    Code::NotJoined,
    16,
    "no joined board matches the requested alias or default",
    "join or initialize a board with `bead board join` or `bead board init`",
);
const THREAD_NOT_FOUND: CodeSpec = input_and_env(
    Code::ThreadNotFound,
    17,
    "no board thread matches the requested ID",
    "list board channels or threads with `bead board channels` or `bead board read`",
);
const CONFIG: CodeSpec = stop_and_ask(
    Code::Config,
    0,
    "a setting or `.beadroll.json` is unusable",
    "fix the named setting or `.beadroll.json`",
);
const IDENTITY: CodeSpec = stop_and_ask(
    Code::Identity,
    1,
    "this machine's replica identity is damaged or duplicated elsewhere",
    REPORT_TO_HUMAN,
);
const KEY_SPACE: CodeSpec = stop_and_ask(
    Code::KeySpace,
    2,
    "no free issue key remains",
    REPORT_TO_HUMAN,
);
const MANIFEST_MISSING: CodeSpec = stop_and_ask(
    Code::ManifestMissing,
    3,
    "the published tracker has no readable manifest",
    REPORT_TO_HUMAN,
);
const FORMAT_UNSUPPORTED: CodeSpec = stop_and_ask(
    Code::FormatUnsupported,
    4,
    "the published tracker's manifest format is unreadable or unsupported by this bead binary",
    "inspect the published manifest or upgrade bead",
);
const ATTEMPT_FORK: CodeSpec = stop_and_ask(
    Code::AttemptFork,
    5,
    "a published claim attempt diverged from the local copy",
    REPORT_TO_HUMAN,
);
const JOURNAL_FORK: CodeSpec = stop_and_ask(
    Code::JournalFork,
    6,
    "this machine's local journal chain is broken or diverged from its published journal",
    REPORT_TO_HUMAN,
);
const REMOTE_DAMAGED: CodeSpec = stop_and_ask(
    Code::RemoteDamaged,
    7,
    "the remote lost objects needed by the published tracker",
    REPORT_TO_HUMAN,
);
const REMOTE_REFUSED: CodeSpec = stop_and_ask(
    Code::RemoteRefused,
    8,
    "the remote refused updates to bead's coordination ref",
    REPORT_TO_HUMAN,
);

impl Code {
    pub const fn spec(self) -> CodeSpec {
        match self {
            Code::AlreadyClaimed => ALREADY_CLAIMED,
            Code::AmbiguousId => AMBIGUOUS_ID,
            Code::AmbiguousTarget => AMBIGUOUS_TARGET,
            Code::AttemptFork => ATTEMPT_FORK,
            Code::ClaimedByOther => CLAIMED_BY_OTHER,
            Code::Config => CONFIG,
            Code::Cycle => CYCLE,
            Code::ExpectationMismatch => EXPECTATION_MISMATCH,
            Code::FormatUnsupported => FORMAT_UNSUPPORTED,
            Code::GitError => GIT_ERROR,
            Code::Identity => IDENTITY,
            Code::InvalidChannel => INVALID_CHANNEL,
            Code::Io => IO,
            Code::IssueNotFound => ISSUE_NOT_FOUND,
            Code::JournalFork => JOURNAL_FORK,
            Code::KeySpace => KEY_SPACE,
            Code::ManifestMissing => MANIFEST_MISSING,
            Code::MessageNotFound => MESSAGE_NOT_FOUND,
            Code::NoRemote => NO_REMOTE,
            Code::NoWorkspace => NO_WORKSPACE,
            Code::NotInitialized => NOT_INITIALIZED,
            Code::NotJoined => NOT_JOINED,
            Code::NotOwner => NOT_OWNER,
            Code::RemoteDamaged => REMOTE_DAMAGED,
            Code::RemoteRefused => REMOTE_REFUSED,
            Code::RemoteUnreachable => REMOTE_UNREACHABLE,
            Code::StatusConflict => STATUS_CONFLICT,
            Code::SyncConflict => SYNC_CONFLICT,
            Code::SyncRepoDamaged => SYNC_REPO_DAMAGED,
            Code::ThreadNotFound => THREAD_NOT_FOUND,
            Code::Timeout => TIMEOUT,
            Code::Unresolved => UNRESOLVED,
            Code::Usage => USAGE,
            Code::Validation => VALIDATION,
            Code::WorkspaceMismatch => WORKSPACE_MISMATCH,
        }
    }
}
