use std::collections::BTreeMap;

use crate::text::strip_bytes;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentData {
    pub file: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicaSegmentRelation {
    MatchesOrBehindRemote,
    LocalExtendsRemote,
    Diverged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateOrigin {
    PublishedPrefix,
    UnpublishedSuffix,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldSegmentTruncate {
    pub file: String,
    pub keep_len: u64,
    pub orig_len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateLine {
    pub file: String,
    pub raw: Vec<u8>,
    pub origin: CandidateOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaSegmentDiff {
    pub relation: ReplicaSegmentRelation,
    pub suffix_lines: Vec<CandidateLine>,
    pub published_lines: Vec<CandidateLine>,
    pub truncate_old: Vec<OldSegmentTruncate>,
    pub remove_old: Vec<String>,
}

pub fn diff_replica_segments(local: &[SegmentData], remote: &[SegmentData]) -> ReplicaSegmentDiff {
    let mut local_sorted: Vec<&SegmentData> = local.iter().collect();
    local_sorted.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    let mut remote_sorted: Vec<&SegmentData> = remote.iter().collect();
    remote_sorted.sort_unstable_by(|a, b| a.file.cmp(&b.file));

    if local_sorted.is_empty() {
        return ReplicaSegmentDiff {
            relation: ReplicaSegmentRelation::MatchesOrBehindRemote,
            suffix_lines: Vec::new(),
            published_lines: Vec::new(),
            truncate_old: Vec::new(),
            remove_old: Vec::new(),
        };
    }

    if remote_sorted.is_empty() {
        let mut suffix_lines = Vec::new();
        let mut remove_old = Vec::new();
        for seg in &local_sorted {
            push_lines(
                &mut suffix_lines,
                &seg.file,
                &seg.bytes,
                CandidateOrigin::UnpublishedSuffix,
            );
            remove_old.push(seg.file.clone());
        }
        return ReplicaSegmentDiff {
            relation: ReplicaSegmentRelation::LocalExtendsRemote,
            suffix_lines,
            published_lines: Vec::new(),
            truncate_old: Vec::new(),
            remove_old,
        };
    }

    let remote_map: BTreeMap<&str, &[u8]> = remote_sorted
        .iter()
        .map(|seg| (seg.file.as_str(), seg.bytes.as_slice()))
        .collect();

    if let Some(diff) = try_matches_or_behind(&local_sorted, &remote_sorted) {
        return diff;
    }
    if let Some(diff) = try_local_extends_remote(&local_sorted, &remote_sorted) {
        return diff;
    }
    build_diverged_diff(&local_sorted, &remote_map)
}

fn try_matches_or_behind(
    local: &[&SegmentData],
    remote: &[&SegmentData],
) -> Option<ReplicaSegmentDiff> {
    let last_local_idx = local.len().checked_sub(1)?;
    for (idx, lseg) in local.iter().enumerate() {
        let rseg = remote.get(idx)?;
        if lseg.file != rseg.file {
            return None;
        }
        if idx < last_local_idx {
            if lseg.bytes != rseg.bytes {
                return None;
            }
        } else if !rseg.bytes.starts_with(&lseg.bytes) {
            return None;
        }
    }
    let mut published_lines = Vec::new();
    for seg in local {
        push_lines(
            &mut published_lines,
            &seg.file,
            &seg.bytes,
            CandidateOrigin::PublishedPrefix,
        );
    }
    Some(ReplicaSegmentDiff {
        relation: ReplicaSegmentRelation::MatchesOrBehindRemote,
        suffix_lines: Vec::new(),
        published_lines,
        truncate_old: Vec::new(),
        remove_old: Vec::new(),
    })
}

fn try_local_extends_remote(
    local: &[&SegmentData],
    remote: &[&SegmentData],
) -> Option<ReplicaSegmentDiff> {
    if local.len() < remote.len() {
        return None;
    }
    let last_remote_idx = remote.len().checked_sub(1)?;
    for (idx, rseg) in remote.iter().enumerate() {
        let lseg = local.get(idx)?;
        if lseg.file != rseg.file {
            return None;
        }
        if idx < last_remote_idx {
            if lseg.bytes != rseg.bytes {
                return None;
            }
        } else if !lseg.bytes.starts_with(&rseg.bytes) {
            return None;
        }
    }

    let mut published_lines = Vec::new();
    let mut suffix_lines = Vec::new();
    let mut truncate_old = Vec::new();
    let mut remove_old = Vec::new();

    for (idx, lseg) in local.iter().enumerate() {
        if idx < last_remote_idx {
            push_lines(
                &mut published_lines,
                &lseg.file,
                &lseg.bytes,
                CandidateOrigin::PublishedPrefix,
            );
        } else if idx == last_remote_idx {
            let keep = remote[idx].bytes.len();
            push_lines(
                &mut published_lines,
                &lseg.file,
                &lseg.bytes[..keep],
                CandidateOrigin::PublishedPrefix,
            );
            if lseg.bytes.len() > keep {
                push_lines(
                    &mut suffix_lines,
                    &lseg.file,
                    &lseg.bytes[keep..],
                    CandidateOrigin::UnpublishedSuffix,
                );
                truncate_old.push(OldSegmentTruncate {
                    file: lseg.file.clone(),
                    keep_len: keep as u64,
                    orig_len: lseg.bytes.len() as u64,
                });
            }
        } else {
            push_lines(
                &mut suffix_lines,
                &lseg.file,
                &lseg.bytes,
                CandidateOrigin::UnpublishedSuffix,
            );
            remove_old.push(lseg.file.clone());
        }
    }

    Some(ReplicaSegmentDiff {
        relation: ReplicaSegmentRelation::LocalExtendsRemote,
        suffix_lines,
        published_lines,
        truncate_old,
        remove_old,
    })
}

fn build_diverged_diff(
    local: &[&SegmentData],
    remote_map: &BTreeMap<&str, &[u8]>,
) -> ReplicaSegmentDiff {
    let mut published_lines = Vec::new();
    let mut suffix_lines = Vec::new();
    let mut truncate_old = Vec::new();
    let mut remove_old = Vec::new();
    let mut diverged = false;

    for lseg in local {
        if diverged {
            if remote_map.get(lseg.file.as_str()) == Some(&lseg.bytes.as_slice()) {
                push_lines(
                    &mut published_lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::PublishedPrefix,
                );
            } else {
                push_lines(
                    &mut suffix_lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::UnpublishedSuffix,
                );
                remove_old.push(lseg.file.clone());
            }
            continue;
        }
        match remote_map.get(lseg.file.as_str()) {
            Some(&rbytes) if rbytes == lseg.bytes.as_slice() => {
                push_lines(
                    &mut published_lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::PublishedPrefix,
                );
            }
            Some(&rbytes) => {
                let common = common_whole_line_prefix(&lseg.bytes, rbytes);
                push_lines(
                    &mut published_lines,
                    &lseg.file,
                    &lseg.bytes[..common],
                    CandidateOrigin::PublishedPrefix,
                );
                push_lines(
                    &mut suffix_lines,
                    &lseg.file,
                    &lseg.bytes[common..],
                    CandidateOrigin::UnpublishedSuffix,
                );
                if common < lseg.bytes.len() {
                    if common > 0 {
                        truncate_old.push(OldSegmentTruncate {
                            file: lseg.file.clone(),
                            keep_len: common as u64,
                            orig_len: lseg.bytes.len() as u64,
                        });
                    } else {
                        remove_old.push(lseg.file.clone());
                    }
                }
                diverged = true;
            }
            None => {
                push_lines(
                    &mut suffix_lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::UnpublishedSuffix,
                );
                remove_old.push(lseg.file.clone());
                diverged = true;
            }
        }
    }

    ReplicaSegmentDiff {
        relation: ReplicaSegmentRelation::Diverged,
        suffix_lines,
        published_lines,
        truncate_old,
        remove_old,
    }
}

fn common_whole_line_prefix(a: &[u8], b: &[u8]) -> usize {
    let mut last_nl = 0usize;
    for (idx, (&x, &y)) in a.iter().zip(b.iter()).enumerate() {
        if x != y {
            return last_nl;
        }
        if x == b'\n' {
            last_nl = idx + 1;
        }
    }
    let min_len = a.len().min(b.len());
    if min_len > 0 && a[min_len - 1] == b'\n' {
        min_len
    } else {
        last_nl
    }
}

fn push_lines(out: &mut Vec<CandidateLine>, file: &str, bytes: &[u8], origin: CandidateOrigin) {
    for raw_line in bytes.split(|&byte| byte == b'\n') {
        if strip_bytes(raw_line).is_empty() {
            continue;
        }
        out.push(CandidateLine {
            file: file.to_owned(),
            raw: raw_line.to_vec(),
            origin,
        });
    }
}
