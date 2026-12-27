use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_git::IoError;

use super::file::Made;
use super::kept;
use crate::journal::{Loaded, claim_files_afresh, claim_keys, segment_files};
use crate::listing::{Keys, Stamp};
use crate::memo::FileKey;
use crate::workspace::Workspace;

#[derive(Debug)]
pub struct Sourced {
    projection: Projection,
    pub(super) sources: Option<Sources>,
    attempt_error: Option<IoError>,
}

impl Sourced {
    pub(super) fn new(
        projection: Projection,
        sources: Option<Sources>,
        attempt_error: Option<IoError>,
    ) -> Sourced {
        Sourced {
            projection,
            sources,
            attempt_error,
        }
    }

    /// An unreadable attempt might conflict with an event that otherwise appears applied.
    pub fn projection_for_confirmation(&self) -> Result<&Projection, IoError> {
        match &self.attempt_error {
            Some(error) => Err(error.clone()),
            None => Ok(&self.projection),
        }
    }

    pub fn state(&self) -> &State {
        self.projection.state()
    }

    pub fn projection(&self) -> &Projection {
        &self.projection
    }

    pub fn into_projection(self) -> Projection {
        self.projection
    }

    pub fn is_current(&self, ws: &Workspace) -> bool {
        self.sources.as_ref().is_some_and(|s| s.unchanged(ws))
    }

    #[cfg(test)]
    pub(crate) fn into_current(self, ws: &Workspace) -> Option<Projection> {
        self.is_current(ws).then_some(self.projection)
    }
}

#[derive(Debug)]
pub(super) struct Sources {
    pub(super) segments: Vec<(String, FileKey)>,
    pub(super) attempts: Arc<[PathBuf]>,
    pub(super) keys: Keys,
    pub(super) stamp: Stamp,
}

impl Sources {
    pub(super) fn of(
        mut segments: Vec<(String, FileKey)>,
        paths: Arc<[PathBuf]>,
        keys: Keys,
        stamp: Option<Stamp>,
    ) -> Option<Sources> {
        if keys.iter().any(Option::is_none) {
            return None;
        }
        segments.sort_by(|a, b| a.0.cmp(&b.0));
        Some(Sources {
            segments,
            attempts: paths,
            keys,
            stamp: stamp?,
        })
    }

    pub(super) fn read(ws: &Workspace, segments: &[PathBuf], loaded: &Loaded) -> Option<Sources> {
        let held = (segments.iter().zip(&loaded.segments))
            .map(|(path, (key, _))| {
                let held = kept(ws, path, *key, JournalOrder::Sequenced, None)?;
                Some((held.path, held.key))
            })
            .collect::<Option<Vec<_>>>()?;
        let keys: Keys = loaded.attempts.iter().map(|attempt| attempt.key).collect();
        let (paths, stamp) = &loaded.listing;
        Sources::of(held, Arc::clone(paths), keys, stamp.clone())
    }

    pub(super) fn made(
        made: &Made,
        paths: Arc<[PathBuf]>,
        keys: Keys,
        stamp: Option<Stamp>,
    ) -> Option<Sources> {
        let segments = (made.files.iter())
            .filter(|held| held.is_segment())
            .map(|held| (held.path.clone(), held.key))
            .collect();
        Sources::of(segments, paths, keys, stamp)
    }

    pub(super) fn unchanged(&self, ws: &Workspace) -> bool {
        self.segments_unchanged(ws) && self.attempts_unchanged(ws)
    }

    fn segments_unchanged(&self, ws: &Workspace) -> bool {
        let Ok(now) = segment_files(ws) else {
            return false;
        };
        now.len() == self.segments.len()
            && now.iter().all(|path| {
                let Some(name) = relative(ws, path) else {
                    return false;
                };
                let at = (self.segments)
                    .binary_search_by(|(held, _)| held.as_str().cmp(name))
                    .ok();
                let was = at.and_then(|at| self.segments.get(at));
                was.is_some_and(|(_, key)| FileKey::of(path) == Some(*key))
            })
    }

    fn attempts_unchanged(&self, ws: &Workspace) -> bool {
        let Ok((paths, Some(stamp))) = claim_files_afresh(ws) else {
            return false;
        };
        let keys = claim_keys(ws, &paths);
        (Arc::ptr_eq(&paths, &self.attempts) || *paths == *self.attempts)
            && (Arc::ptr_eq(&keys, &self.keys) || *keys == *self.keys)
            && *stamp == *self.stamp
    }
}

fn relative<'p>(ws: &Workspace, path: &'p Path) -> Option<&'p str> {
    path.strip_prefix(&ws.events_dir).ok()?.to_str()
}
