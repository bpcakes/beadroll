//! Protocols are written as async functions over effects, so that a simulator can suspend them.

use std::pin::pin;
use std::task::{Context, Poll, Waker};

use crate::error::Error;

/// No effect on a store suspends, so the first poll completes a command.
pub(crate) fn completed<T>(command: impl Future<Output = T>) -> Option<T> {
    match pin!(command).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(ended) => Some(ended),
        Poll::Pending => None,
    }
}

pub(crate) fn suspended() -> Error {
    Error::Validation("a command was suspended".to_owned())
}
