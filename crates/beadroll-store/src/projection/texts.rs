use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;

use beadroll_core::id::EventId;
use beadroll_core::state::{State, TextPlace, TextsGeneration};

use crate::fs::write_cache_parts;
use crate::layout;
use crate::workspace::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextFileAccess {
    Read,
    Append,
}

const MAGIC: &[u8; 16] = b"bead texts 2\n\0\0\0";

pub(super) const START: u64 = 32;

pub(crate) fn texts_path(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::PROJECTION_TEXTS)
}

pub(super) fn read_wanted(
    ws: &Workspace,
    state: &mut State,
    wanted: &[(EventId, TextPlace)],
) -> bool {
    if wanted.is_empty() {
        return true;
    }
    let file = state
        .texts_file()
        .and_then(|generation| open(ws, generation, TextFileAccess::Read));
    file.is_some_and(|file| read_in(&file, state, wanted))
}

pub(super) fn open(
    ws: &Workspace,
    generation: TextsGeneration,
    access: TextFileAccess,
) -> Option<File> {
    let file = (OpenOptions::new()
        .read(true)
        .write(access == TextFileAccess::Append))
    .open(texts_path(ws))
    .ok()?;
    let mut head = [0u8; START as usize];
    file.read_exact_at(&mut head, 0).ok()?;
    (head.get(..16) == Some(&MAGIC[..]) && head.get(16..) == Some(&generation.as_bytes()[..]))
        .then_some(file)
}

pub(super) fn read_in(file: &File, state: &mut State, wanted: &[(EventId, TextPlace)]) -> bool {
    read_with(file, wanted, |uid, place, bytes| {
        state.read_texts(uid, place, bytes).is_ok()
    })
}

pub(super) fn read_with(
    file: &File,
    wanted: &[(EventId, TextPlace)],
    mut load: impl FnMut(EventId, TextPlace, &[u8]) -> bool,
) -> bool {
    let mut bytes = Vec::new();
    for (uid, place) in wanted {
        bytes.resize(place.len as usize, 0);
        if file.read_exact_at(&mut bytes, place.at).is_err() || !load(*uid, *place, &bytes) {
            return false;
        }
    }
    true
}

pub(super) fn start(ws: &Workspace, generation: TextsGeneration, texts: &[u8]) -> bool {
    let parts: [&[u8]; 3] = [MAGIC, generation.as_bytes(), texts];
    write_cache_parts(&texts_path(ws), &parts, &ws.settings.failpoints).is_ok()
}

pub(super) fn append(ws: &Workspace, file: &File, at: u64, texts: &[u8]) -> bool {
    if texts.is_empty() {
        return true;
    }
    let written = file.write_all_at(texts, at).is_ok();
    ws.settings.failpoints.hit("projection.texts-appended");
    written
}
