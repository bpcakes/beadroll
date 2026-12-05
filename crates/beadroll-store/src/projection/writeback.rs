use beadroll_core::projection::Projection;

use super::file::{self, Made};
use super::texts::{self, TextFileAccess};
use super::{SLACK, projection_path, texts_path};
use crate::fs::{LockedFile, abandoned, write_cache_parts};
use crate::workspace::Workspace;

pub(super) fn save(ws: &Workspace, mut made: Made, projection: &mut Projection) {
    if made.files.is_empty() || !ws.events_dir.is_dir() {
        return;
    }
    abandoned::remove(&[&projection_path(ws), &texts_path(ws)]);
    ws.settings.failpoints.hit("projection.before-save");
    let catch_up = file::CatchUp::of(projection);
    let generation = projection.state().texts_file();
    if let Some(generation) = generation
        && let Some(file) = texts::open(ws, generation, TextFileAccess::Append)
        && let Ok(file) = LockedFile::lock(file)
        && let Ok(len) = file.metadata().map(|meta| meta.len())
    {
        let read = projection.state().placed_text_bytes();
        let anew = len > texts::START + 2 * read + SLACK && {
            let wanted = projection.state().all_wanted_texts();
            texts::read_in(&file, projection.state_mut(), &wanted)
                && projection.state_mut().write_texts_anew()
        };
        if !anew {
            let Some(write) = projection.prepare_append(len) else {
                return;
            };
            let encoded = write.encoded();
            made.texts = write.generation();
            if texts::append(ws, &file, len, &encoded.texts)
                && write_cache_parts(
                    &projection_path(ws),
                    &file::parts(&file::head(&made, encoded, catch_up), encoded),
                    &ws.settings.failpoints,
                )
                .is_ok()
            {
                write.written();
            }
            return;
        }
    }
    let Ok(write) = projection.prepare_rewrite(texts::START) else {
        return;
    };
    let encoded = write.encoded();
    let generation = write.generation();
    made.texts = generation;
    if texts::start(ws, generation, &encoded.texts)
        && write_cache_parts(
            &projection_path(ws),
            &file::parts(&file::head(&made, encoded, catch_up), encoded),
            &ws.settings.failpoints,
        )
        .is_ok()
    {
        write.written();
    }
}
