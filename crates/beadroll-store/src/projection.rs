mod extension;
mod file;
mod sources;
mod texts;
mod writeback;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::EventId;
use beadroll_core::projection::{Appended, Extended, Projection, decode_state, project};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use file::{Held, Made};
use sources::Sources;

use crate::fs::{content_sum, read_keyed};
use crate::journal::{
    ContentSums, ViewError, claim_files_afresh, claim_keys, folder_name, load_journal, load_listed,
    read_accepted, segment_files,
};
use crate::layout;
use crate::listing::{Keys, Stamp};
use crate::memo::FileKey;
use crate::projection::texts::TextFileAccess;
use crate::workspace::Workspace;

pub use extension::{extend_appended, extend_projection};
pub use sources::Sourced;
pub(crate) use texts::texts_path;
use writeback::save;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalFile {
    Attempt,
    Segment,
}

const SLACK: u64 = 1 << 20;

const TAIL: u64 = if cfg!(test) { 4 } else { 64 };

pub(crate) fn projection_path(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::PROJECTION)
}

pub fn projection(ws: &Workspace) -> Result<Projection, ViewError> {
    Ok(projection_sourced(ws)?.into_projection())
}

pub fn projection_sourced(ws: &Workspace) -> Result<Sourced, ViewError> {
    match current(ws, Want::Projection, None)? {
        Now::Projection(projection, sources) => Ok(Sourced::new(*projection, sources)),
        Now::State(_) => Ok(Sourced::new(project(load_journal(ws)?)?, None)),
    }
}

pub fn projection_hydrated(ws: &Workspace) -> Result<Sourced, ViewError> {
    match current(ws, Want::Full, None)? {
        Now::Projection(projection, sources) => Ok(Sourced::new(*projection, sources)),
        Now::State(_) => Ok(Sourced::new(project(load_journal(ws)?)?, None)),
    }
}

pub fn projection_hydrated_deferring(
    ws: &Workspace,
    discarded: &mut Vec<Projection>,
) -> Result<Sourced, ViewError> {
    match current(ws, Want::Full, Some(discarded))? {
        Now::Projection(projection, sources) => Ok(Sourced::new(*projection, sources)),
        Now::State(_) => Ok(Sourced::new(project(load_journal(ws)?)?, None)),
    }
}

pub(crate) fn state(ws: &Workspace) -> Result<State, ViewError> {
    Ok(match current(ws, Want::Texts, None)? {
        Now::State(state) => *state,
        Now::Projection(projection, _) => projection.into_state(),
    })
}

pub(crate) fn outline(ws: &Workspace) -> Result<State, ViewError> {
    Ok(match current(ws, Want::Outline, None)? {
        Now::State(state) => *state,
        Now::Projection(projection, _) => projection.into_state(),
    })
}

pub fn read_texts(
    ws: &Workspace,
    state: &mut State,
    uids: impl IntoIterator<Item = EventId>,
) -> bool {
    let wanted = state.wanted_texts(uids);
    read_wanted(ws, state, &wanted)
}

fn read_all(ws: &Workspace, state: &mut State) -> bool {
    let wanted = state.all_wanted_texts();
    read_wanted(ws, state, &wanted)
}

fn read_wanted(
    ws: &Workspace,
    state: &mut State,
    wanted: &[(EventId, beadroll_core::state::TextPlace)],
) -> bool {
    if wanted.is_empty() {
        return true;
    }
    let file = state
        .texts_file()
        .and_then(|generation| texts::open(ws, generation, TextFileAccess::Read));
    file.is_some_and(|file| texts::read_in(&file, state, wanted))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    Projection,
    Full,
    Texts,
    Outline,
}

enum Now {
    State(Box<State>),
    Projection(Box<Projection>, Option<Sources>),
}

fn current(
    ws: &Workspace,
    want: Want,
    discarded: Option<&mut Vec<Projection>>,
) -> Result<Now, ViewError> {
    ws.settings.failpoints.hit("projection.read");
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    let Some(build) = ws.settings.build.as_deref() else {
        let loaded = load_listed(ws, &segments, ContentSums::Skip)?;
        return Ok(if matches!(want, Want::Projection | Want::Full) {
            let sources = Sources::read(ws, &segments, &loaded);
            Now::Projection(Box::new(project(loaded.journal)?), sources)
        } else {
            Now::State(Box::new(replay(loaded.journal)?))
        });
    };
    let stored = file::read(&projection_path(ws)).filter(|stored| stored.made.build == build);
    if let (Some(stored), Some(seen)) = (stored, held(ws, &segments, JournalFile::Segment))
        && let Some(tails) = grown(&stored.made, &seen, stored.written)
        && let Some(now) = from_stored(ws, stored, seen, &tails, want, discarded)?
    {
        return Ok(now);
    }
    let loaded = load_listed(ws, &segments, ContentSums::Compute)?;
    let sources = Sources::read(ws, &segments, &loaded);
    let mut projection = project(loaded.journal)?;
    let read = (segments.iter().zip(loaded.segments))
        .map(|(path, (key, sum))| kept(ws, path, key, JournalFile::Segment, sum))
        .chain(loaded.attempts.iter().map(|attempt| {
            kept(
                ws,
                &attempt.path,
                attempt.key,
                JournalFile::Attempt,
                attempt.sum,
            )
        }))
        .collect::<Option<Vec<Held>>>();
    if let Some(files) = read.filter(|_| loaded.whole) {
        let build = build.to_owned();
        let texts = [0; 16];
        save(
            ws,
            Made {
                build,
                files,
                texts,
            },
            &mut projection,
        );
    }
    Ok(Now::Projection(Box::new(projection), sources))
}

fn from_stored(
    ws: &Workspace,
    stored: file::Stored,
    seen: Vec<Held>,
    tails: &[Tail],
    want: Want,
    discarded: Option<&mut Vec<Projection>>,
) -> Result<Option<Now>, ViewError> {
    let file = Some(stored.made.texts);
    let settled = stored.written;
    let size = stored.size;
    let listed = if tails.is_empty() {
        let Some(listed) = attempts(ws)? else {
            return Ok(None);
        };
        if same(&stored.made, &seen, &listed.held, settled) {
            return Ok(unchanged(ws, stored, seen, listed, want, discarded));
        }
        Some(listed)
    } else {
        None
    };
    let mut records = (stored.catch_up == file::CatchUp::Extend).then(Appended::new);
    let Some(read) = read_tails(ws, tails, records.as_mut()) else {
        return Ok(None);
    };
    let listed = match listed {
        None => attempts(ws)?,
        known => known,
    };
    let Some(listed) = listed else {
        return Ok(None);
    };
    let Some((now, sources)) = appended(ws, &stored.made, read, listed, records.as_mut(), settled)
    else {
        return Ok(None);
    };
    let tail = now
        .journal_bytes()
        .saturating_sub(stored.made.journal_bytes());
    let Some(mut projection) = stored.decode(&ws.settings.failpoints) else {
        return Ok(None);
    };
    projection.state_mut().set_texts_file(file);
    let mut projection = if let Some(records) = records {
        let Extended::Applied(projection) = extend_appended(ws, projection, records)? else {
            return Ok(None);
        };
        projection
    } else {
        Box::new(projection)
    };
    if kept_for(want, tail, size) {
        save(ws, now, &mut projection);
    }
    projection.let_go();
    if !matches!(want, Want::Projection | Want::Outline) && !read_all(ws, projection.state_mut()) {
        if let Some(discarded) = discarded {
            discarded.push(*projection);
        }
        return Ok(None);
    }
    Ok(Some(Now::Projection(projection, sources)))
}

fn unchanged(
    ws: &Workspace,
    stored: file::Stored,
    seen: Vec<Held>,
    listed: Listed,
    want: Want,
    discarded: Option<&mut Vec<Projection>>,
) -> Option<Now> {
    let file = Some(stored.made.texts);
    if matches!(want, Want::Texts | Want::Outline) {
        let mut state = decode_state(&stored.state).ok()?;
        state.set_texts_file(file);
        return (want == Want::Outline || read_all(ws, &mut state))
            .then(|| Now::State(Box::new(state)));
    }
    let mut projection = stored.decode(&ws.settings.failpoints)?;
    projection.state_mut().set_texts_file(file);
    projection.let_go();
    if want == Want::Full && !read_all(ws, projection.state_mut()) {
        if let Some(discarded) = discarded {
            discarded.push(projection);
        }
        return None;
    }
    let seen = seen.into_iter().map(|held| (held.path, held.key)).collect();
    let sources = Sources::of(seen, listed.paths, listed.keys, listed.stamp);
    Some(Now::Projection(Box::new(projection), sources))
}

fn kept_for(want: Want, tail: u64, size: u64) -> bool {
    want != Want::Projection || tail.saturating_mul(TAIL) > size
}

fn held(ws: &Workspace, paths: &[PathBuf], journal_file: JournalFile) -> Option<Vec<Held>> {
    (paths.iter())
        .map(|path| kept(ws, path, FileKey::of(path), journal_file, None))
        .collect()
}

fn kept(
    ws: &Workspace,
    path: &Path,
    key: Option<FileKey>,
    kind: JournalFile,
    sum: Option<[u8; 16]>,
) -> Option<Held> {
    let path = path.strip_prefix(&ws.events_dir).ok()?.to_str()?.to_owned();
    Some(Held {
        path,
        key: key?,
        kind,
        sum,
    })
}

fn same(made: &Made, segments: &[Held], attempts: &[Held], settled: i128) -> bool {
    let files: HashMap<&str, &Held> = (made.files.iter())
        .map(|held| (held.path.as_str(), held))
        .collect();
    files.len() == segments.len() + attempts.len()
        && (segments.iter().chain(attempts)).all(|now| {
            (files.get(now.path.as_str())).is_some_and(|was| {
                was.key == now.key && was.kind == now.kind && was.key.settled_before(settled)
            })
        })
}

struct Tail {
    path: String,
    from: u64,
    grew: bool,
    sum: Option<[u8; 16]>,
}

fn grown(made: &Made, segments: &[Held], settled: i128) -> Option<Vec<Tail>> {
    let before: HashMap<&str, &Held> = (made.files.iter())
        .filter(|held| held.is_segment())
        .map(|held| (held.path.as_str(), held))
        .collect();
    let mut last: HashMap<&str, &str> = HashMap::new();
    for held in made.files.iter().filter(|held| held.is_segment()) {
        let was = last.entry(machine(&held.path)).or_insert(&held.path);
        *was = (*was).max(held.path.as_str());
    }
    let mut tails = Vec::new();
    for now in segments {
        let (from, sum) = match before.get(now.path.as_str()) {
            Some(was) if now.key == was.key && was.key.settled_before(settled) => continue,
            Some(was) if now.key == was.key => (was.key.len(), Some(was.sum?)),
            Some(was)
                if now.key.same_file(&was.key)
                    && now.key.len() > was.key.len()
                    && last.get(machine(&now.path)) == Some(&now.path.as_str()) =>
            {
                (was.key.len(), was.sum)
            }
            Some(_) => return None,
            None => {
                let after = (last.get(machine(&now.path)))?;
                if now.path.as_str() <= *after {
                    return None;
                }
                (0, None)
            }
        };
        tails.push(Tail {
            path: now.path.clone(),
            from,
            grew: now.key.len() > from,
            sum,
        });
    }
    let still: HashSet<&str> = segments.iter().map(|held| held.path.as_str()).collect();
    before
        .keys()
        .all(|path| still.contains(path))
        .then_some(tails)
}

fn resummed(ws: &Workspace, path: &Path, was: &Held, now: &Held) -> Option<Held> {
    let (data, key) = read_keyed(path).ok()?;
    let key = key.filter(|key| *key == now.key)?;
    if was.sum != Some(content_sum(&data)) {
        return None;
    }
    kept(ws, path, Some(key), JournalFile::Attempt, was.sum)
}

fn machine(path: &str) -> &str {
    path.split('/').next().unwrap_or_default()
}

fn read_tails(
    ws: &Workspace,
    tails: &[Tail],
    mut records: Option<&mut Appended>,
) -> Option<Vec<Held>> {
    if records.is_none() && tails.iter().any(|tail| tail.grew) {
        return None;
    }
    let mut read = Vec::with_capacity(tails.len());
    for tail in tails {
        let path = ws.events_dir.join(&tail.path);
        ws.settings.failpoints.hit("journal.before-read");
        let Ok((data, Some(key))) = read_keyed(&path) else {
            return None;
        };
        let from = usize::try_from(tail.from).unwrap_or(usize::MAX);
        let (before, after) = (data.get(..from)?, data.get(from..)?);
        if tail.sum.is_some_and(|sum| content_sum(before) != sum)
            || after.last().is_some_and(|last| *last != b'\n')
        {
            return None;
        }
        if !after.is_empty() {
            let batch = records.as_deref_mut()?;
            batch.add_segment(after, &folder_name(&path, 1), &path.display().to_string());
            if !batch.is_readable() {
                return None;
            }
        }
        read.push(kept(
            ws,
            &path,
            Some(key),
            JournalFile::Segment,
            Some(content_sum(&data)),
        )?);
    }
    Some(read)
}

struct Listed {
    paths: Arc<[PathBuf]>,
    keys: Keys,
    stamp: Option<Stamp>,
    held: Vec<Held>,
}

fn attempts(ws: &Workspace) -> Result<Option<Listed>, ViewError> {
    let (paths, stamp) = claim_files_afresh(ws)?;
    let keys = claim_keys(ws, &paths);
    let held = (paths.iter().zip(keys.iter().copied()))
        .map(|(path, key)| kept(ws, path, key, JournalFile::Attempt, None))
        .collect::<Option<Vec<Held>>>();
    Ok(held.map(|held| Listed {
        paths,
        keys,
        stamp,
        held,
    }))
}

fn appended(
    ws: &Workspace,
    made: &Made,
    read: Vec<Held>,
    listed: Listed,
    mut records: Option<&mut Appended>,
    settled: i128,
) -> Option<(Made, Option<Sources>)> {
    let before: HashMap<&str, &Held> = (made.files.iter())
        .filter(|held| held.kind == JournalFile::Attempt)
        .map(|held| (held.path.as_str(), held))
        .collect();
    let still: HashSet<&str> = listed.held.iter().map(|held| held.path.as_str()).collect();
    if !before.keys().all(|path| still.contains(path)) {
        return None;
    }
    let mut files: Vec<Held> = Vec::new();
    for (path, now) in listed.paths.iter().zip(listed.held) {
        match before.get(now.path.as_str()) {
            Some(was) if was.key == now.key && was.key.settled_before(settled) => {
                files.push(now);
                continue;
            }
            Some(was) if was.key != now.key => return None,
            Some(was) => {
                files.push(resummed(ws, path, was, &now)?);
                continue;
            }
            None => {}
        }
        let batch = records.as_deref_mut()?;
        let Ok((data, Some(key))) = read_accepted(ws, path) else {
            return None;
        };
        let origin = path.display().to_string();
        let replica = folder_name(path, 2);
        batch.add_attempt(&data, &replica, &origin);
        if !batch.is_readable() {
            return None;
        }
        files.extend(kept(
            ws,
            path,
            Some(key),
            JournalFile::Attempt,
            Some(content_sum(&data)),
        ));
    }
    let mut read: HashMap<String, Held> = (read.into_iter())
        .map(|held| (held.path.clone(), held))
        .collect();
    let mut segments: Vec<Held> = (made.files.iter())
        .filter(|held| held.is_segment())
        .map(|held| {
            read.remove(held.path.as_str())
                .unwrap_or_else(|| held.clone())
        })
        .collect();
    segments.extend(read.into_values());
    segments.sort_by(|a, b| a.path.cmp(&b.path));
    segments.extend(files);
    let made = Made {
        build: made.build.clone(),
        files: segments,
        texts: made.texts,
    };
    let sources = Sources::made(&made, listed.paths, listed.keys, listed.stamp);
    Some((made, sources))
}

#[cfg(test)]
mod tests;
