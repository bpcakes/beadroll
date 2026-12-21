use std::ffi::OsString;

use beadroll_core::board::TargetMatch;
use beadroll_core::code::Code;

use super::ReadTarget;
use crate::commands::fields::require_field;
use crate::commands::{Failure, ProjectTarget, ProjectionSpec, ProjectionVariant, parse_fields};

pub(crate) const LIST: ProjectionSpec = ProjectionSpec {
    target: ProjectTarget::ArrayKeys(&["boards", "retained"]),
    fields: &[&[
        "alias",
        "workspace",
        "store_id",
        "dir",
        "prefix",
        "ref_name",
        "kind",
        "object_format",
        "replica",
        "binding_epoch",
        "remote",
        "ssh_command",
        "default",
        "handle",
        "last_sync",
        "error",
    ]],
    variants: &[],
};

pub(crate) const CHANNELS: ProjectionSpec = ProjectionSpec::array_key(
    "channels",
    &[&[
        "channel",
        "open",
        "resolved",
        "archived",
        "retracted",
        "messages",
        "latest_at_ms",
        "latest_at",
    ]],
);

pub(crate) const SEARCH: ProjectionSpec = ProjectionSpec::array_key(
    "matches",
    &[&[
        "board",
        "workspace",
        "ref_name",
        "id",
        "uid",
        "thread_id",
        "thread_uid",
        "is_root",
        "channel",
        "kind",
        "status",
        "author",
        "at_ms",
        "at",
        "excerpt",
        "stale",
    ]],
);

pub(crate) const PENDING: ProjectionSpec = ProjectionSpec::array_key(
    "items",
    &[&[
        "board",
        "id",
        "uid",
        "channel",
        "kind",
        "status",
        "earliest_at_ms",
        "earliest_at",
        "snoozed_until_ms",
        "snoozed_until",
        "requesters",
        "handoffs",
        "requests",
        "replies",
        "body",
        "author",
        "options",
        "recommend",
        "links",
    ]],
);

pub(crate) const INBOX: ProjectionSpec = ProjectionSpec::array_key(
    "items",
    &[&[
        "board",
        "id",
        "uid",
        "thread_id",
        "thread_uid",
        "channel",
        "priority",
        "type",
        "author",
        "at_ms",
        "at",
        "truncated",
        "kind",
        "reply_to",
        "reply_to_uid",
        "added_handles",
        "body",
        "options",
        "recommend",
        "links",
    ]],
);

const COMMON: &[&str] = &[
    "id",
    "uid",
    "channel",
    "status",
    "kind",
    "root_retracted",
    "awaiting",
    "awaiting_you",
    "requests",
];
const SUMMARY: &[&str] = &[
    "replies",
    "latest_at_ms",
    "latest_at",
    "author",
    "body",
    "options",
    "recommend",
    "links",
];
const DETAIL: &[&str] = &["messages", "total_messages", "has_more", "status_reason"];

pub(super) const THREAD: ProjectionVariant = ProjectionVariant {
    when: "thread",
    target: ProjectTarget::ObjectKey("thread"),
    fields: &[COMMON, DETAIL],
};
pub(crate) const READ: ProjectionSpec =
    ProjectionSpec::array_key("threads", &[COMMON, SUMMARY]).variants(&[THREAD]);

pub(super) fn read_fields(
    target: &ReadTarget,
    raw: &[OsString],
) -> Result<Option<Vec<String>>, Failure> {
    let allowed = match target {
        ReadTarget::All | ReadTarget::Channel(_) => READ.fields,
        ReadTarget::Thread(_) => THREAD.fields,
        ReadTarget::Auto(_) => &[COMMON, SUMMARY, DETAIL],
    };
    let columns = parse_fields(raw, allowed)?;
    if let Some(names) = &columns
        && names.iter().any(|name| SUMMARY.contains(&name.as_str()))
        && names.iter().any(|name| DETAIL.contains(&name.as_str()))
    {
        return Err(Failure::new(
            Code::Validation,
            "--fields cannot combine list-only and thread-only fields. See `bead schema board read --json` for both sets.",
        ));
    }
    Ok(columns)
}

pub(super) fn check_resolved_fields(
    target: &TargetMatch,
    columns: &[String],
) -> Result<(), Failure> {
    let allowed = match target {
        TargetMatch::Thread(_) => THREAD.fields,
        TargetMatch::Channel(_) => READ.fields,
    };
    columns
        .iter()
        .try_for_each(|name| require_field(name, allowed))
}
