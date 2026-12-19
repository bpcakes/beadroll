mod encode;

use crate::id::{EventId, ReplicaId};
use crate::json::WriteError;

pub use encode::{encode_board_event, validate_requested_handles};

pub const DEFAULT_THREAD_KIND: &str = "fyi";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorMeta {
    pub name: String,
    pub agent: Option<String>,
    pub thread: Option<String>,
    pub project: Option<String>,
}

impl ActorMeta {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            agent: None,
            thread: None,
            project: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ThreadStatus {
    Open,
    Resolved,
    Archived,
}

impl ThreadStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Archived => "archived",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }

    pub const fn clears_awaiting(self) -> bool {
        matches!(self, Self::Resolved | Self::Archived)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AwaitAnswerKind {
    Explicit,
    Auto,
    Both,
}

impl AwaitAnswerKind {
    pub const fn includes_explicit(self) -> bool {
        matches!(self, Self::Explicit | Self::Both)
    }

    pub const fn includes_auto(self) -> bool {
        matches!(self, Self::Auto | Self::Both)
    }

    pub const fn as_wire_slice(self) -> &'static [&'static str] {
        match self {
            Self::Explicit => &["explicit"],
            Self::Auto => &["auto"],
            Self::Both => &["explicit", "auto"],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClearAwaiting {
    #[default]
    Keep,
    Clear,
}

impl ClearAwaiting {
    pub const fn is_clear(self) -> bool {
        matches!(self, Self::Clear)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RetractState {
    Active,
    Retracted,
}

impl RetractState {
    pub const fn is_retracted(self) -> bool {
        matches!(self, Self::Retracted)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageAwaitDelta {
    pub await_answer: Option<AwaitAnswerKind>,
    pub await_add: Vec<String>,
    pub await_clear: ClearAwaiting,
}

impl MessageAwaitDelta {
    pub fn is_empty(&self) -> bool {
        self.await_answer.is_none() && self.await_add.is_empty() && !self.await_clear.is_clear()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadAwaitDelta {
    pub await_replace: Option<Vec<String>>,
    pub await_add: Vec<String>,
    pub await_clear: ClearAwaiting,
    pub kind: Option<String>,
}

impl ThreadAwaitDelta {
    pub fn has_await_mutation(&self) -> bool {
        self.await_replace.is_some() || !self.await_add.is_empty() || self.await_clear.is_clear()
    }

    pub fn is_empty(&self) -> bool {
        !self.has_await_mutation() && self.kind.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardOp {
    ThreadOpen {
        channel: String,
        body: String,
        kind: String,
        awaiting: Vec<String>,
    },
    MessageAdd {
        thread_uid: EventId,
        body: String,
        reply_to: Option<EventId>,
        await_delta: MessageAwaitDelta,
    },
    ThreadStatus {
        thread_uid: EventId,
        status: ThreadStatus,
        reason: Option<String>,
    },
    ThreadAwait {
        thread_uid: EventId,
        delta: ThreadAwaitDelta,
    },
    MessageRetract {
        message_uid: EventId,
        state: RetractState,
        reason: Option<String>,
    },
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardEvent {
    pub id: EventId,
    pub replica: ReplicaId,
    pub deps: Vec<EventId>,
    pub actor: ActorMeta,
    pub op: BoardOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TroubleKind {
    Invalid,
    Quarantined,
    Flaw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardDiagnostic {
    pub kind: TroubleKind,
    pub event: Option<EventId>,
    pub target: Option<EventId>,
    pub origin: Option<String>,
    pub problem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("event id must be a UUIDv7")]
    NotUuidV7,
    #[error("event timestamp exceeds MAX_MILLIS")]
    TimestampOutOfRange,
    #[error("event has {count} deps, maximum is {max}")]
    TooManyDeps { count: usize, max: usize },
    #[error("event cannot depend on itself")]
    SelfDependency,
    #[error("event target cannot equal event id for this op")]
    SelfTarget,
    #[error("invalid board handle {0:?}")]
    InvalidHandle(String),
    #[error("invalid board actor metadata: {0}")]
    InvalidActor(&'static str),
    #[error("invalid board channel {0:?}")]
    InvalidChannel(String),
    #[error("message body must be non-empty")]
    EmptyBody,
    #[error("message body is {len} bytes, maximum is {max}")]
    BodyTooLarge { len: usize, max: usize },
    #[error("reason is {len} bytes, maximum is {max}")]
    ReasonTooLarge { len: usize, max: usize },
    #[error("thread kind must be non-empty")]
    EmptyKind,
    #[error("requested {count} handles, maximum is {max}")]
    TooManyHandles { count: usize, max: usize },
    #[error("thread_await must specify at least one await or kind mutation")]
    EmptyThreadAwait,
    #[error("message_add cannot combine await_clear with await_answer")]
    ConflictingAwaitMutation,
    #[error("encoded board event line is {len} bytes, maximum is {max}")]
    LineTooLarge { len: usize, max: usize },
    #[error("json encoding error: {0}")]
    Json(#[from] WriteError),
}
