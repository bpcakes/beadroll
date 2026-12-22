mod borrowed;
mod envelope;

use crate::id::EventId;
use crate::json::{Int, Object, Value, member};
use crate::key::number_too_long;
use crate::op::{IntegerField, OpName};
use crate::state::Dangling;
use crate::text::repr_str;

pub(crate) use envelope::{Data, Envelope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldScope {
    Editable,
    Create,
}

pub const FORMAT: i64 = 1;

pub mod status {
    pub const OPEN: &str = "open";
    pub const IN_PROGRESS: &str = "in_progress";
    pub const BLOCKED: &str = "blocked";
    pub const DEFERRED: &str = "deferred";
    pub const CLOSED: &str = "closed";
    pub const TOMBSTONE: &str = "tombstone";
}

pub mod issue_type {
    pub const TASK: &str = "task";
    pub const BUG: &str = "bug";
    pub const FEATURE: &str = "feature";
    pub const EPIC: &str = "epic";
}

pub const STATUSES: [&str; 6] = [
    status::OPEN,
    status::IN_PROGRESS,
    status::BLOCKED,
    status::DEFERRED,
    status::CLOSED,
    status::TOMBSTONE,
];

pub const DONE: [&str; 2] = [status::CLOSED, status::TOMBSTONE];

pub const BLOCKS: &str = "blocks";

pub const PARENT_CHILD: &str = "parent-child";

pub const MAX_NESTING: usize = 100;

pub const ESTIMATE_MIN: i64 = 0;

pub const ESTIMATE_MAX: i64 = 2_147_483_647;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Str,
    Int,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Title,
    Description,
    Design,
    AcceptanceCriteria,
    Notes,
    Priority,
    IssueType,
    Assignee,
    EstimatedMinutes,
    ExternalRef,
    Status,
    CreatedAt,
    UpdatedAt,
    ClosedAt,
    CloseReason,
    CreatedBy,
}

impl Field {
    pub const ALL: [Field; 16] = [
        Field::Title,
        Field::Description,
        Field::Design,
        Field::AcceptanceCriteria,
        Field::Notes,
        Field::Priority,
        Field::IssueType,
        Field::Assignee,
        Field::EstimatedMinutes,
        Field::ExternalRef,
        Field::Status,
        Field::CreatedAt,
        Field::UpdatedAt,
        Field::ClosedAt,
        Field::CloseReason,
        Field::CreatedBy,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Field::Title => "title",
            Field::Description => "description",
            Field::Design => "design",
            Field::AcceptanceCriteria => "acceptance_criteria",
            Field::Notes => "notes",
            Field::Priority => "priority",
            Field::IssueType => "issue_type",
            Field::Assignee => "assignee",
            Field::EstimatedMinutes => "estimated_minutes",
            Field::ExternalRef => "external_ref",
            Field::Status => "status",
            Field::CreatedAt => "created_at",
            Field::UpdatedAt => "updated_at",
            Field::ClosedAt => "closed_at",
            Field::CloseReason => "close_reason",
            Field::CreatedBy => "created_by",
        }
    }

    pub fn from_name(name: &str) -> Option<Field> {
        Field::ALL.into_iter().find(|field| field.name() == name)
    }

    pub fn kind(self) -> FieldType {
        match self {
            Field::Priority | Field::EstimatedMinutes => FieldType::Int,
            _ => FieldType::Str,
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    pub fn bookkeeping(self) -> bool {
        matches!(self, Field::CreatedAt | Field::UpdatedAt | Field::CreatedBy)
    }
}

impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

pub const REQUIRED_FIELDS: [Field; 4] = [
    Field::Title,
    Field::Priority,
    Field::IssueType,
    Field::Status,
];

pub const REGISTERS: [Field; 10] = [
    Field::Title,
    Field::Description,
    Field::Design,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Priority,
    Field::IssueType,
    Field::Assignee,
    Field::EstimatedMinutes,
    Field::ExternalRef,
];

pub(crate) const EXPORT_FIELDS: [Field; 16] = [
    Field::Title,
    Field::Description,
    Field::Design,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Status,
    Field::Priority,
    Field::IssueType,
    Field::Assignee,
    Field::EstimatedMinutes,
    Field::CreatedAt,
    Field::CreatedBy,
    Field::UpdatedAt,
    Field::ClosedAt,
    Field::CloseReason,
    Field::ExternalRef,
];

pub(crate) fn is_int(value: &Value) -> bool {
    matches!(value, Value::Int(_) | Value::Bool(_))
}

fn number(value: &Value) -> Option<Int> {
    IntegerField::read(value).map(|value| value.number())
}

fn str_or_none(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null | Value::Str(_)))
}

fn object_or_none(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null | Value::Object(_)))
}

pub fn event_problem(event: &Value) -> Option<String> {
    borrowed::Borrowed::of(event).checked_id().err()
}

pub(crate) fn fields_problem(fields: &Value, scope: FieldScope) -> Option<String> {
    let Value::Object(fields) = fields else {
        return Some("fields is not an object".into());
    };
    for (name, value) in fields.iter() {
        let Some(field) = Field::from_name(name)
            .filter(|field| scope == FieldScope::Create || !field.bookkeeping())
        else {
            return Some(format!("field {} is not writable", repr_str(name)));
        };
        if *value == Value::Null {
            if REQUIRED_FIELDS.contains(&field) || field == Field::CreatedAt {
                return Some(format!("field {} cannot be cleared", repr_str(name)));
            }
            continue;
        }
        let typed = match field.kind() {
            FieldType::Str => matches!(value, Value::Str(_)),
            FieldType::Int => is_int(value),
        };
        if !typed {
            return Some(format!("field {} has the wrong type", repr_str(name)));
        }
        if field == Field::Priority
            && !number(value).is_some_and(|p| Int::from(0) <= p && p <= Int::from(4))
        {
            return Some("priority is out of range".into());
        }
        if field == Field::Status
            && let Value::Str(status) = value
            && !STATUSES.contains(&status.as_str())
            && !status_shaped(status)
        {
            return Some(format!("unknown status {}", repr_str(status)));
        }
    }
    None
}

pub fn status_shaped(status: &str) -> bool {
    let mut chars = status.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && status.chars().count() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

pub(crate) fn data_of(event: &Value) -> Option<&Object> {
    event.get("data").and_then(Value::as_object)
}

pub(crate) fn checked_attempt(value: Value) -> Result<Value, String> {
    borrowed::Borrowed::of(&value).attempt_id()?;
    Ok(value)
}

pub fn payload_problem(event: &Value) -> Option<String> {
    borrowed::Borrowed::of(event).payload_problem()
}

pub(crate) fn payload_problem_of(
    op: &str,
    data: Option<&Object>,
    id: Option<EventId>,
    issue: Option<&str>,
) -> Option<String> {
    let get = |key: &str| data.and_then(|d| member(d, key));
    let Some(name) = OpName::from_name(op) else {
        return Some(format!("unknown operation {}", repr_str(op)));
    };
    let strings = |key: &str| match get(key) {
        None => true,
        Some(Value::Array(items)) => items.iter().all(|item| matches!(item, Value::Str(_))),
        Some(_) => false,
    };
    match name {
        OpName::Create => {
            let names_itself = id.is_some() && issue.and_then(EventId::parse) == id;
            if !names_itself {
                Some("create event does not name itself as the issue".into())
            } else {
                create_problem(data, &strings)
            }
        }
        OpName::Set => match get("fields") {
            None => Some("fields is not an object".into()),
            Some(fields) => fields_problem(fields, FieldScope::Editable),
        },
        OpName::DepAdd | OpName::DepRemove => {
            let has_to = data.is_some_and(|d| member(d, "to").is_some());
            let target = if has_to || name == OpName::DepAdd {
                get("to")
            } else {
                get("key")
            };
            let valid_target = matches!(target, Some(Value::Str(t)) if !t.is_empty());
            if !valid_target || !str_or_none(get("type")) {
                return Some(format!("{op} event has no valid target"));
            }
            let (member_name, valid) = if name == OpName::DepAdd {
                ("meta", object_or_none(get("meta")))
            } else {
                ("key", str_or_none(get("key")))
            };
            (!valid).then(|| format!("{op} event has a malformed {}", repr_str(member_name)))
        }
        OpName::LabelAdd | OpName::LabelRemove | OpName::LabelSet => {
            (!strings("labels")).then(|| format!("{op} event has malformed labels"))
        }
        OpName::Comment => {
            let text_valid = matches!(get("text"), None | Some(Value::Str(_)));
            (!text_valid || !str_or_none(get("author")))
                .then(|| "comment event is malformed".into())
        }
        OpName::Claim | OpName::Release | OpName::Close | OpName::Reopen | OpName::Delete => {
            for key in ["mode", "takeover", "reason", "claim"] {
                if !str_or_none(get(key)) {
                    return Some(format!("{op} event has a malformed {}", repr_str(key)));
                }
            }
            (!get("generation").is_none_or(is_int))
                .then(|| "claim event has a malformed generation".into())
        }
        OpName::Init => None,
    }
}

fn create_problem(data: Option<&Object>, strings: &dyn Fn(&str) -> bool) -> Option<String> {
    let get = |key: &str| data.and_then(|d| member(d, key));
    match get("key") {
        Some(Value::Str(key)) if !key.is_empty() && !number_too_long(key) => {}
        _ => return Some("create event has no valid 'key'".into()),
    }
    if let Some(fields) = get("fields")
        && let Some(problem) = fields_problem(fields, FieldScope::Create)
    {
        return Some(problem);
    }
    let extra_valid = matches!(get("extra"), None | Some(Value::Object(_)));
    let comments_valid = matches!(get("comments"), None | Some(Value::Array(_)));
    if !strings("labels") || !extra_valid || !comments_valid {
        return Some("create event has malformed labels, extra or comments".into());
    }
    let dangling_valid = match get("dangling") {
        None => true,
        Some(Value::Array(items)) => items.iter().all(Dangling::valid_value),
        Some(_) => false,
    };
    if !dangling_valid {
        return Some("create event has malformed dangling dependencies".into());
    }
    for comment in get("comments")
        .and_then(Value::as_array)
        .unwrap_or_default()
    {
        let Value::Object(comment) = comment else {
            return Some("create event has a malformed comment".into());
        };
        let text_valid = matches!(comment.get("text"), Some(Value::Str(_)));
        let present = ["author", "created_at"].iter().all(|key| {
            comment
                .get(*key)
                .is_some_and(|v| matches!(v, Value::Null | Value::Str(_)))
        });
        let legacy_valid = matches!(
            comment.get("legacy_id"),
            None | Some(Value::Null | Value::Str(_) | Value::Int(_))
        );
        let imported = !comment.contains_key("uid") && !comment.contains_key("where");
        if !text_valid || !present || !legacy_valid || !imported {
            return Some("create event has a malformed comment".into());
        }
    }
    None
}

pub fn write_problem(event: &Value) -> Option<String> {
    let op = event
        .get("op")
        .and_then(Value::as_str)
        .and_then(OpName::from_name);
    if !matches!(op, Some(OpName::Create | OpName::Set)) {
        return None;
    }
    if op == Some(OpName::Create)
        && let Some(parent) = data_of(event).and_then(|d| d.get("parent"))
    {
        if !parent
            .as_str()
            .is_some_and(|id| crate::id::EventId::parse(id).is_some())
        {
            return Some("create event has a malformed 'parent'".into());
        }
        if event.get("id") == Some(parent) {
            return Some("create event names itself as its 'parent'".into());
        }
        let caused =
            (event.get("deps").and_then(Value::as_array)).is_some_and(|deps| deps.contains(parent));
        if !caused {
            return Some("create event names a 'parent' that is not among its deps".into());
        }
        let key = data_of(event)
            .and_then(|d| d.get("key"))
            .and_then(Value::as_str);
        if key.and_then(crate::key::child_number).is_none() {
            return Some("create event names a 'parent' but has no PARENT.N 'key'".into());
        }
    }
    let fields = data_of(event)
        .and_then(|d| d.get("fields"))
        .and_then(Value::as_object)?;
    for name in ["priority", "estimated_minutes"] {
        let value = fields.get(name);
        if let Some(Value::Bool(_)) = value {
            return Some(format!("field {} has the wrong type", repr_str(name)));
        }
        if name == "estimated_minutes"
            && let Some(value) = value.filter(|v| **v != Value::Null)
            && !number(value)
                .is_some_and(|m| Int::from(ESTIMATE_MIN) <= m && m <= Int::from(ESTIMATE_MAX))
        {
            return Some(format!(
                "estimated_minutes must be between {ESTIMATE_MIN} and {ESTIMATE_MAX}"
            ));
        }
    }
    None
}
