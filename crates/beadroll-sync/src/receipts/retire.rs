use std::path::PathBuf;

use beadroll_core::json::{Fields, Format, Value, write};
use beadroll_store::{
    Actor, FileMode, Workspace, ensure_pending_writable, json_text, receipt_files, remove,
    write_atomic,
};

use crate::error::Error;

/// A step towards receipts being gone, with one write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step<N> {
    /// No command is recognized by it any more, but it still tells of an accepted attempt.
    Blank(N),
    Remove(N),
}

pub(crate) fn remove_each<N>(receipts: Vec<N>) -> Vec<Step<N>> {
    receipts.into_iter().map(Step::Remove).collect()
}

/// Takes away receipts of which any may have come last. If only some were gone when it stops, one
/// that is left could answer for a later one, so none goes before all of them are blank.
pub(crate) fn retire_together<N: Clone>(receipts: Vec<N>) -> Vec<Step<N>> {
    let mut steps = match receipts.len() {
        0 | 1 => Vec::new(),
        _ => receipts.iter().cloned().map(Step::Blank).collect(),
    };
    steps.extend(remove_each(receipts));
    steps
}

/// Receipts of one actor that are to go.
#[derive(Default)]
pub(crate) struct ReceiptFiles(Vec<Step<PathBuf>>);

impl ReceiptFiles {
    /// Those that can never answer, or not while a later one is there, which stays.
    pub(super) fn obsolete(receipts: Vec<PathBuf>) -> Self {
        Self(remove_each(receipts))
    }

    pub(super) fn superseded(receipts: Vec<PathBuf>) -> Self {
        Self(retire_together(receipts))
    }

    pub(crate) fn retire(self, ws: &Workspace, actor: &Actor) -> Result<(), Error> {
        for step in self.0 {
            match step {
                Step::Blank(receipt) => {
                    let text = blank(actor)?;
                    let failpoints = &ws.settings.failpoints;
                    write_atomic(&receipt, text.as_bytes(), FileMode::Private, failpoints)?;
                }
                Step::Remove(receipt) => remove(&receipt)?,
            }
        }
        Ok(())
    }
}

/// The receipt of no command, since each one has arguments.
fn blank(actor: &Actor) -> Result<String, Error> {
    let receipt = Fields::new()
        .with("actor", actor.value.clone())
        .with("args", Value::Null)
        .with("request", Value::Null);
    Ok(write(&receipt.into_value(), Format::SORTED_ASCII)?)
}

pub(crate) fn actor_receipts(ws: &Workspace, actor: &Actor) -> Result<ReceiptFiles, Error> {
    let mut matched = Vec::new();
    for receipt in receipt_files(ws)? {
        let Ok(data) = std::fs::read(&receipt) else {
            continue;
        };
        let Ok(Value::Object(recorded)) = json_text(&data) else {
            continue;
        };
        if recorded.get("actor") == Some(&actor.value) {
            matched.push(receipt);
        }
    }
    if !matched.is_empty() {
        ensure_pending_writable(ws)?;
    }
    Ok(ReceiptFiles::superseded(matched))
}
