use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) use beadroll_core::board::watch::StreamMode;
use beadroll_core::board::{BoardProjection, InboxLimit, RetractState};
use beadroll_git::ObjectFormat;
use beadroll_store::{BoardBinding, BoardStore, ForceMode, RegistryEntry, SetDefault};
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode, SshCommandUpdate};

use crate::commands::Failure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListScope {
    Active,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullMode {
    Online,
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FieldChange {
    Keep,
    Set(String),
    Clear,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LeaveTarget {
    Alias(String),
    Store(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeaveMode {
    Retain,
    Forget(ForceMode),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadTarget {
    All,
    Auto(String),
    Channel(String),
    Thread(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WaitTarget {
    All,
    Inbox,
    Auto(String),
    Channel(String),
    Thread(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitTimeout {
    Finite(Duration),
    Infinite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoardSelect {
    Single(Option<String>),
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoardScope {
    Single,
    Multi,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkippedBoard {
    pub(crate) board: String,
    pub(crate) code: beadroll_core::code::Code,
    pub(crate) message: String,
}

pub(crate) struct SelectedBoards {
    pub(crate) boards: Vec<SelectedBoard>,
    pub(crate) scope: BoardScope,
    pub(crate) skipped: Vec<SkippedBoard>,
    pub(crate) warnings: Vec<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InboxAdvance {
    Commit,
    Peek,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AwaitAction {
    Escalate(String),
    Set(Vec<String>),
    Clear,
}

#[derive(Debug)]
pub(crate) struct InitArgs {
    pub(crate) remote: String,
    pub(crate) alias: Option<String>,
    pub(crate) prefix: String,
    pub(crate) ref_name: String,
    pub(crate) object_format: Option<ObjectFormat>,
    pub(crate) handle: Option<String>,
    pub(crate) ssh_command: Option<String>,
    pub(crate) set_default: SetDefault,
}

#[derive(Debug)]
pub(crate) struct JoinArgs {
    pub(crate) remote: String,
    pub(crate) alias: Option<String>,
    pub(crate) ref_name: String,
    pub(crate) handle: Option<String>,
    pub(crate) ssh_command: Option<String>,
    pub(crate) set_default: SetDefault,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct RebindArgs {
    pub(crate) alias: String,
    pub(crate) new_remote: String,
    pub(crate) ssh_command: SshCommandUpdate,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct ConfigArgs {
    pub(crate) handle: FieldChange,
    pub(crate) default: FieldChange,
    pub(crate) ssh_command: SshCommandUpdate,
    pub(crate) board: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ListArgs {
    pub(crate) scope: ListScope,
}

#[derive(Debug)]
pub(crate) struct LeaveArgs {
    pub(crate) target: LeaveTarget,
    pub(crate) mode: LeaveMode,
}

#[derive(Debug)]
pub(crate) struct RekeyArgs {
    pub(crate) board: Option<String>,
    pub(crate) force: ForceMode,
}

#[derive(Debug)]
pub(crate) struct WhoamiArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
}

#[derive(Debug)]
pub(crate) struct PrimeArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct ChannelsArgs {
    pub(crate) board: Option<String>,
    pub(crate) scope: ListScope,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct ReadArgs {
    pub(crate) resolve_links: bool,
    pub(crate) target: ReadTarget,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) kinds: Vec<String>,
    pub(crate) scope: ListScope,
    pub(crate) limit: Option<usize>,
    pub(crate) pull: PullMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingView {
    Active,
    Snoozed,
}

#[derive(Debug)]
pub(crate) struct SnoozeArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) thread_id: String,
    pub(crate) duration: Option<Duration>,
}

#[derive(Debug)]
pub(crate) struct PendingArgs {
    pub(crate) view: PendingView,
    pub(crate) select: BoardSelect,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) channel: Option<String>,
    pub(crate) kinds: Vec<String>,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct InboxArgs {
    pub(crate) select: BoardSelect,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) limit: InboxLimit,
    pub(crate) advance: InboxAdvance,
    pub(crate) pull: PullMode,
}

#[derive(Debug)]
pub(crate) struct WaitArgs {
    pub(crate) target: WaitTarget,
    pub(crate) select: BoardSelect,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) after: Option<String>,
    pub(crate) pull: PullMode,
    pub(crate) timeout: WaitTimeout,
    pub(crate) interval: Duration,
    pub(crate) stream: StreamMode,
    pub(crate) cursor_file: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct PostArgs {
    pub(crate) channel: String,
    pub(crate) body: String,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) kind: String,
    pub(crate) ask: Vec<String>,
    pub(crate) write_mode: BoardWriteMode,
}

#[derive(Debug)]
pub(crate) struct ChoiceArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) thread_id: String,
    pub(crate) reply_to: Option<String>,
    pub(crate) key: String,
}

#[derive(Debug)]
pub(crate) enum AckMode {
    Command(Option<String>),
    Triage(String),
}

#[derive(Debug)]
pub(crate) struct AckArgs {
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) thread_id: String,
    pub(crate) mode: AckMode,
}

#[derive(Debug)]
pub(crate) struct ReplyArgs {
    pub(crate) thread_id: String,
    pub(crate) body: String,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) reply_to: Option<String>,
    pub(crate) ask: Vec<String>,
    pub(crate) await_mode: ReplyAwaitMode,
    pub(crate) write_mode: BoardWriteMode,
}

#[derive(Debug)]
pub(crate) struct AwaitArgs {
    pub(crate) thread_id: String,
    pub(crate) action: AwaitAction,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) write_mode: BoardWriteMode,
}

#[derive(Debug)]
pub(crate) struct StatusTransitionArgs {
    pub(crate) thread_id: String,
    pub(crate) reason: Option<String>,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) write_mode: BoardWriteMode,
}

#[derive(Debug)]
pub(crate) struct RetractArgs {
    pub(crate) message_id: String,
    pub(crate) reason: Option<String>,
    pub(crate) board: Option<String>,
    pub(crate) as_handle: Option<OsString>,
    pub(crate) target_state: RetractState,
    pub(crate) force: ForceMode,
    pub(crate) write_mode: BoardWriteMode,
}

pub(crate) struct SelectedBoard {
    pub(crate) registry_key: Option<beadroll_store::FileKey>,
    pub(crate) alias: String,
    pub(crate) entry: RegistryEntry,
    pub(crate) store: BoardStore,
    pub(crate) machine_handle: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh,
    Stale,
}

impl Freshness {
    pub(crate) const fn is_stale(self) -> bool {
        matches!(self, Self::Stale)
    }
}

pub(crate) struct ReadSnapshot {
    pub(crate) binding: BoardBinding,
    pub(crate) projection: BoardProjection,
    pub(crate) freshness: Freshness,
    pub(crate) warnings: Vec<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PullFallbackNotice {
    Detailed,
    Redacted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoardAgent {
    Claude,
    Codex,
    Cursor,
    Antigravity,
}

impl BoardAgent {
    pub(crate) const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Cursor, Self::Antigravity];

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Antigravity => "antigravity",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OnboardArgs {
    pub(crate) agent: Option<BoardAgent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HookArgs {
    pub(crate) agent: BoardAgent,
    pub(crate) board: Option<String>,
    pub(crate) timeout: Duration,
}
