use std::ffi::OsStr;

use beadroll_store::Workspace;
use beadroll_sync::{NetworkMode, destination, publish_soon_at, publish_soon_to};

pub(crate) enum Published<T> {
    Unsent { held: T, warning: Option<String> },
    Exchanged { warning: Option<String> },
}

impl<T> Published<T> {
    pub(crate) fn warning(&self) -> Option<&str> {
        match self {
            Published::Unsent { warning, .. } | Published::Exchanged { warning } => {
                warning.as_deref()
            }
        }
    }
}

pub(crate) fn after_releasing<T, R>(held: T, next: impl FnOnce() -> R) -> R {
    drop(held);
    next()
}

pub(crate) fn publish_first<T>(
    ws: &Workspace,
    network: NetworkMode,
    remote: Option<&OsStr>,
    held: T,
) -> Published<T> {
    match destination(ws, network, remote) {
        None => Published::Unsent {
            held,
            warning: None,
        },
        Some(Err(error)) => Published::Unsent {
            held,
            warning: publish_soon_at(ws, Some(Err(error))),
        },
        Some(Ok(endpoint)) => {
            drop(held);
            Published::Exchanged {
                warning: publish_soon_to(ws, &endpoint),
            }
        }
    }
}

#[cfg(test)]
mod tests;
