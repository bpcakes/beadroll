use beadroll_git::{Env, Hasher, Objects, RawTrees, Refs, SessionError, Trees};

use crate::Error;

pub(super) fn warm_up(start: Result<(), SessionError>) -> Result<(), Error> {
    match start {
        Ok(()) | Err(SessionError::Broken) => Ok(()),
        Err(SessionError::Cancelled) => Err(beadroll_store::Error::Cancelled.into()),
        Err(SessionError::Timeout) => Err(beadroll_store::Error::Timeout.into()),
    }
}

#[derive(Debug)]
pub(super) struct Helpers {
    pub objects: Objects,
    pub hasher: Hasher,
    pub trees: Trees,
    pub raw_trees: RawTrees,
    pub refs: Refs,
}

impl Helpers {
    pub(super) fn new(env: &Env) -> Self {
        Self {
            objects: Objects::new(env),
            hasher: Hasher::new(env),
            trees: Trees::new(env),
            raw_trees: RawTrees::new(env),
            refs: Refs::new(env),
        }
    }

    pub(super) fn before_fetch(&mut self) {
        self.hasher.stop();
        self.trees.stop();
        self.raw_trees.stop();
    }

    pub(super) fn after_fetch(&mut self) -> Result<(), Error> {
        warm_up(self.hasher.start())?;
        warm_up(self.trees.start())
    }

    pub(super) fn stop(&mut self) {
        self.objects.stop();
        self.before_fetch();
        self.refs.stop();
    }
}
