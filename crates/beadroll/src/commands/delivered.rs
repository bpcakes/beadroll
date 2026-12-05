use super::Failure;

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

    pub(crate) fn done(self) -> Result<(), Failure> {
        (self.0)()
    }
}
