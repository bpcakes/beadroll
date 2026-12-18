use crate::event::{DONE, Field};
use crate::id::EventId;
use crate::json::Value;
use crate::state::{IdMap, Issue, Knowledge, StatusEntry, ValueField};

fn write_entry<V>(
    k: &Knowledge,
    tags: &mut IdMap<V>,
    (at, eid): (usize, EventId),
    value: V,
    supersede: &[EventId],
) {
    tags.retain(|old, _| !(supersede.contains(old) || k.saw_at(at, *old)));
    tags.insert(eid, value);
}

pub(super) fn write_register(
    k: &Knowledge,
    issue: &mut Issue,
    field: ValueField,
    stamp: (usize, EventId),
    value: Value,
    supersede: &[EventId],
) {
    issue
        .reg
        .with_value_mut(field, |tags| write_entry(k, tags, stamp, value, supersede));
    let raw = field.field();
    if matches!(raw, Field::ClosedAt | Field::CloseReason) {
        issue.stamps.wrote(raw, raw);
    }
}

pub(super) fn write_status(
    k: &Knowledge,
    issue: &mut Issue,
    stamp: (usize, EventId),
    status: &str,
    when: &str,
    reason: Option<&str>,
    supersede: &[EventId],
) {
    let (closed_at, close_reason) = if DONE.contains(&status) {
        (
            Some(Value::from(when)),
            Some(Value::from(reason.unwrap_or_default())),
        )
    } else {
        (None, None)
    };
    let entry = StatusEntry {
        status: Value::from(status),
        closed_at,
        close_reason,
    };
    issue
        .reg
        .with_status_mut(|tags| write_entry(k, tags, stamp, entry, supersede));
    let notes_before = issue.reopen_notes.len();
    issue.reopen_notes.retain(|event, _| {
        issue
            .reg
            .status()
            .is_some_and(|tags| tags.contains_key(event))
    });
    if issue.reopen_notes.len() != notes_before {
        issue.texts_changed();
    }
    issue.stamps.wrote(Field::ClosedAt, Field::Status);
    issue.stamps.wrote(Field::CloseReason, Field::Status);
}
