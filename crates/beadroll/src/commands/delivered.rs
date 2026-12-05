//! What a command does once its answer is on standard output, and only then.

use super::Failure;

/// What a command does once its answer has reached standard output, and only then: `recap` marks
/// what it showed as seen, `claim --next` and `takeover` retire their receipts. A run whose answer
/// is never written, to a reader that went away or by a write that failed, does nothing of it.
pub(crate) struct Delivered(Box<dyn FnOnce() -> Result<(), Failure>>);

impl std::fmt::Debug for Delivered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Delivered")
    }
}

impl Delivered {
    pub(crate) fn new(then: impl FnOnce() -> Result<(), Failure> + 'static) -> Delivered {
        Delivered(Box::new(then))
    }

    /// Does it, the answer written.
    pub(crate) fn done(self) -> Result<(), Failure> {
        (self.0)()
    }
}
