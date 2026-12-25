use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_core::json::Fields;
use beadroll_git::Deadline;

use crate::commands::board::{WaitArgs, WaitTarget, WaitTimeout};
use crate::commands::{ExitKind, Failure};

pub(super) struct WaitWindow {
    pub(super) deadline: Deadline,
    duration: Option<Duration>,
    target: WaitTarget,
}

impl WaitWindow {
    pub(super) fn new(args: &WaitArgs, enclosing: Deadline) -> Self {
        let duration = match args.timeout {
            WaitTimeout::Finite(duration) => Some(duration),
            WaitTimeout::Infinite => None,
        };
        let requested = duration.map_or(Deadline::Never, Deadline::after);
        Self {
            deadline: requested.min(enclosing),
            duration: duration.filter(|_| requested <= enclosing),
            target: args.target.clone(),
        }
    }

    // Apply this only to watch preparation and polling. A stalled output or
    // cursor write must retain its own diagnosis, even at the same deadline.
    pub(super) fn explain(&self, error: Failure) -> Failure {
        let Some(duration) = self.duration else {
            return error;
        };
        if error.code != Code::Timeout
            || error.exit_kind() == ExitKind::Interrupted
            || !self.deadline.expired()
        {
            return error;
        }
        let target = match &self.target {
            WaitTarget::All => "matching event".to_owned(),
            WaitTarget::Inbox(_) => "inbox event".to_owned(),
            WaitTarget::Channel(ch) => format!("event in channel {ch}"),
            WaitTarget::Thread(id) => format!("event on thread {id}"),
            WaitTarget::Auto(raw) => format!("event for {raw:?}"),
        };
        Failure::new(
            Code::Timeout,
            format!("board wait reached its {duration:?} limit before the next {target}"),
        )
        .with_details(Fields::new().with("reason", "wait_timeout").into_value())
        .with_hint("increase --timeout or use --timeout inf to wait indefinitely")
    }
}
