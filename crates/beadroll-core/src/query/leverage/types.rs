use crate::id::EventId;
use crate::json::{Fields, Value};
use crate::op::IntegerField;
use crate::state::Issue;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Priority,
    Leverage,
    Recent,
    EpicFinish,
}

impl SortOrder {
    pub const ALL: [SortOrder; 4] = [
        SortOrder::Priority,
        SortOrder::Leverage,
        SortOrder::Recent,
        SortOrder::EpicFinish,
    ];

    pub const NAMES: [&'static str; 4] = [
        SortOrder::Priority.as_str(),
        SortOrder::Leverage.as_str(),
        SortOrder::Recent.as_str(),
        SortOrder::EpicFinish.as_str(),
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SortOrder::Priority => "priority",
            SortOrder::Leverage => "leverage",
            SortOrder::Recent => "recent",
            SortOrder::EpicFinish => "epic-finish",
        }
    }

    pub fn named(name: &str) -> Option<SortOrder> {
        match name {
            "priority" => Some(SortOrder::Priority),
            "leverage" => Some(SortOrder::Leverage),
            "recent" => Some(SortOrder::Recent),
            "epic-finish" | "epic_finish" => Some(SortOrder::EpicFinish),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpicProgress {
    pub id: String,
    pub uid: EventId,
    pub title: String,
    pub priority: IntegerField,
    pub done: usize,
    pub total: usize,
    pub ready: usize,
    pub held: usize,
    pub blocked: bool,
    pub closed: bool,
}

impl EpicProgress {
    pub fn remaining(&self) -> usize {
        self.total.saturating_sub(self.done)
    }

    pub fn ready_to_close(&self) -> bool {
        !self.closed && self.total > 0 && self.done == self.total && !self.blocked
    }

    pub fn to_value(&self) -> Value {
        Fields::new()
            .with("id", self.id.as_str())
            .with("uid", self.uid.to_string())
            .with("title", self.title.as_str())
            .with("priority", self.priority.to_value())
            .with("done", self.done as i64)
            .with("total", self.total as i64)
            .with("remaining", self.remaining() as i64)
            .with("ready", self.ready as i64)
            .with("held", self.held as i64)
            .with("ready_to_close", self.ready_to_close())
            .into_value()
    }
}

impl From<&EpicProgress> for Value {
    fn from(progress: &EpicProgress) -> Value {
        progress.to_value()
    }
}

impl From<EpicProgress> for Value {
    fn from(progress: EpicProgress) -> Value {
        progress.to_value()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueLeverage {
    pub effective_priority: IntegerField,
    pub unblocks_now: usize,
    pub unblocks_transitive: usize,
    pub downstream_depth: usize,
    pub epic_remaining: Option<usize>,
}

impl IssueLeverage {
    pub fn to_value(&self) -> Value {
        Fields::new()
            .with("effective_priority", self.effective_priority.to_value())
            .with("unblocks_now", self.unblocks_now as i64)
            .with("unblocks_transitive", self.unblocks_transitive as i64)
            .with("downstream_depth", self.downstream_depth as i64)
            .with_some(
                "epic_remaining",
                self.epic_remaining.map(|n| Value::from(n as i64)),
            )
            .into_value()
    }
}

impl From<&IssueLeverage> for Value {
    fn from(leverage: &IssueLeverage) -> Value {
        leverage.to_value()
    }
}

#[derive(Clone, Debug)]
pub struct Bottleneck<'a> {
    pub blocker: &'a Issue,
    pub effective_priority: IntegerField,
    pub blocked: Vec<&'a Issue>,
}
