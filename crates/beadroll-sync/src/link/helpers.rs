use beadroll_git::{Env, Hasher, Objects, Refs, Trees};

#[derive(Debug)]
pub(super) struct Helpers {
    pub objects: Objects,
    pub hasher: Hasher,
    pub trees: Trees,
    pub refs: Refs,
}

impl Helpers {
    pub(super) fn new(env: &Env) -> Self {
        Self {
            objects: Objects::new(env),
            hasher: Hasher::new(env),
            trees: Trees::new(env),
            refs: Refs::new(env),
        }
    }

    pub(super) fn before_fetch(&mut self) {
        self.hasher.stop();
        self.trees.stop();
    }

    pub(super) fn after_fetch(&mut self) {
        let _ = self.hasher.start();
        let _ = self.trees.start();
    }

    pub(super) fn stop(&mut self) {
        self.objects.stop();
        self.before_fetch();
        self.refs.stop();
    }
}
