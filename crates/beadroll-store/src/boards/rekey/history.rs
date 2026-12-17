use std::io::Read as _;

use beadroll_core::id::ReplicaId;

use super::super::io::{
    dir_entry_names_at, open_existing_dir_if_present, open_existing_subdir_at,
    open_pinned_regular_at,
};
use crate::workspace::Workspace;

/// Read bounded regular `events/<replica>/*.fork-*` archive bytes safely using `NOFOLLOW` and
/// `NONBLOCK` opens, skipping symlinks, non-regular files, and unreadable/oversized entries.
pub fn read_board_fork_history_files(
    ws: &Workspace,
    max_bytes_per_file: u64,
) -> (Vec<(ReplicaId, Vec<u8>)>, Vec<ReplicaId>) {
    let mut files = Vec::new();
    let mut replicas = Vec::new();
    let Ok(Some(events_fd)) = open_existing_dir_if_present(&ws.events_dir) else {
        return (files, replicas);
    };
    let Ok(replica_names) = dir_entry_names_at(&events_fd, &ws.events_dir) else {
        return (files, replicas);
    };
    for name in replica_names {
        let Some(replica) = ReplicaId::parse(&name) else {
            continue;
        };
        let Ok(Some((replica_fd, folder))) =
            open_existing_subdir_at(&events_fd, &ws.events_dir, &name)
        else {
            continue;
        };
        replicas.push(replica);
        let Ok(entries) = dir_entry_names_at(&replica_fd, &folder) else {
            continue;
        };
        for fname in entries {
            if !fname.contains(".fork-") {
                continue;
            }
            let Ok(file) = open_pinned_regular_at(&replica_fd, &fname) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if meta.len() > max_bytes_per_file {
                continue;
            }
            let mut buf = Vec::new();
            if file.take(max_bytes_per_file).read_to_end(&mut buf).is_ok() {
                files.push((replica, buf));
            }
        }
    }
    (files, replicas)
}
