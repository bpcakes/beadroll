use std::io::{BufRead as _, BufReader};
use std::path::Path;

use beadroll_core::board::BOARD_MAX_EVENT_BYTES;
use beadroll_core::id::ReplicaId;

use super::super::io::{
    dir_entry_names_at, open_existing_dir_if_present, open_existing_subdir_at,
    open_pinned_regular_at,
};
use crate::workspace::Workspace;

#[derive(Debug, Default)]
pub struct BoardForkHistoryScan {
    pub replicas: Vec<ReplicaId>,
    pub warnings: Vec<String>,
    pub unreadable_archives: Vec<String>,
}

/// Extract the `.fork-...` archival group suffix shared by all segments archived during the same
/// replica fork merge.
pub fn fork_archive_group(file_name: &str) -> &str {
    match file_name.find(".fork-") {
        Some(idx) => &file_name[idx..],
        None => file_name,
    }
}

/// Stream bounded lines from `events/<replica>/*.fork-*` regular archives using `NOFOLLOW` and
/// `NONBLOCK` opens, supporting arbitrarily large segments without loading whole files into memory
/// and surfacing unreadable or oversized entries as diagnostics rather than silently dropping them.
pub fn stream_board_fork_history(
    ws: &Workspace,
    mut on_line: impl FnMut(ReplicaId, &[u8]),
) -> BoardForkHistoryScan {
    stream_board_fork_history_grouped(ws, |replica, _group, line| on_line(replica, line))
}

/// Same as [`stream_board_fork_history`], additionally passing each archive file's `.fork-*`
/// snapshot group so callers can settle distinct fork generations independently.
pub fn stream_board_fork_history_grouped(
    ws: &Workspace,
    mut on_line: impl FnMut(ReplicaId, &str, &[u8]),
) -> BoardForkHistoryScan {
    let mut scan = BoardForkHistoryScan::default();
    let events_fd = match open_existing_dir_if_present(&ws.events_dir) {
        Ok(Some(fd)) => fd,
        Ok(None) => return scan,
        Err(err) => {
            let msg = format!(
                "could not open board events directory {} for fork history: {err}",
                ws.events_dir.display()
            );
            scan.unreadable_archives.push(msg.clone());
            scan.warnings.push(msg);
            return scan;
        }
    };
    let replica_names = match dir_entry_names_at(&events_fd, &ws.events_dir) {
        Ok(names) => names,
        Err(err) => {
            let msg = format!(
                "could not list board events directory {} for fork history: {err}",
                ws.events_dir.display()
            );
            scan.unreadable_archives.push(msg.clone());
            scan.warnings.push(msg);
            return scan;
        }
    };
    for name in replica_names {
        let Some(replica) = ReplicaId::parse(&name) else {
            continue;
        };
        let (replica_fd, folder) = match open_existing_subdir_at(&events_fd, &ws.events_dir, &name)
        {
            Ok(Some(pair)) => pair,
            Ok(None) => continue,
            Err(err) => {
                let msg = format!("could not inspect fork history for replica {replica}: {err}");
                scan.unreadable_archives.push(msg.clone());
                scan.warnings.push(msg);
                continue;
            }
        };
        scan.replicas.push(replica);
        let entries = match dir_entry_names_at(&replica_fd, &folder) {
            Ok(entries) => entries,
            Err(err) => {
                let msg = format!(
                    "could not list fork history directory {}: {err}",
                    folder.display()
                );
                scan.unreadable_archives.push(msg.clone());
                scan.warnings.push(msg);
                continue;
            }
        };
        for fname in entries {
            if !fname.contains(".fork-") {
                continue;
            }
            let path = folder.join(&fname);
            let file = match open_pinned_regular_at(&replica_fd, &fname) {
                Ok(file) => file,
                Err(err) => {
                    let msg = format!("could not read fork archive {}: {err}", path.display());
                    scan.unreadable_archives.push(msg.clone());
                    scan.warnings.push(msg);
                    continue;
                }
            };
            let group = fork_archive_group(&fname);
            stream_bounded_lines(
                file,
                &path,
                replica,
                group,
                &mut on_line,
                &mut scan.warnings,
                &mut scan.unreadable_archives,
            );
        }
    }
    scan
}

fn stream_bounded_lines(
    file: std::fs::File,
    path: &Path,
    replica: ReplicaId,
    group: &str,
    on_line: &mut impl FnMut(ReplicaId, &str, &[u8]),
    warnings: &mut Vec<String>,
    unreadable_archives: &mut Vec<String>,
) {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut oversized = false;
    let mut skipped_oversized = 0usize;

    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) => break,
            Ok(buf) => buf,
            Err(err) => {
                let msg = format!(
                    "truncated read while scanning fork archive {}: {err}",
                    path.display()
                );
                unreadable_archives.push(msg.clone());
                warnings.push(msg);
                break;
            }
        };
        let consumed = if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            let part = &chunk[..nl_pos];
            if !oversized && line.len() + part.len() <= BOARD_MAX_EVENT_BYTES {
                line.extend_from_slice(part);
                on_line(replica, group, &line);
            } else {
                skipped_oversized += 1;
            }
            line.clear();
            oversized = false;
            nl_pos + 1
        } else {
            if !oversized {
                if line.len() + chunk.len() <= BOARD_MAX_EVENT_BYTES {
                    line.extend_from_slice(chunk);
                } else {
                    line.clear();
                    oversized = true;
                }
            }
            chunk.len()
        };
        reader.consume(consumed);
    }
    if !oversized && !line.is_empty() {
        on_line(replica, group, &line);
    } else if oversized {
        skipped_oversized += 1;
    }
    if skipped_oversized > 0 {
        warnings.push(format!(
            "skipped {skipped_oversized} oversized line(s) while scanning fork archive {}",
            path.display()
        ));
    }
}
