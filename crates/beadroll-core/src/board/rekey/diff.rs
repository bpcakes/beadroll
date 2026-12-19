use std::collections::{BTreeMap, BTreeSet};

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
    pub matches_remote: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaSegmentDiff {
    pub relation: ReplicaSegmentRelation,
    pub lines: Vec<CandidateLine>,
    pub truncate_old: Vec<OldSegmentTruncate>,
    pub remove_old: Vec<String>,
}

pub fn diff_replica_segments(local: &[SegmentData], remote: &[SegmentData]) -> ReplicaSegmentDiff {
    let mut local_sorted: Vec<&SegmentData> = local.iter().collect();
    local_sorted.sort_unstable_by(|a, b| a.file.cmp(&b.file));
    let mut remote_sorted: Vec<&SegmentData> = remote.iter().collect();
    remote_sorted.sort_unstable_by(|a, b| a.file.cmp(&b.file));

    if is_segment_prefix(&local_sorted, &remote_sorted) {
        let mut lines = Vec::new();
        let no_lookup = BTreeSet::new();
        for seg in local_sorted {
            push_lines(
                &mut lines,
                &seg.file,
                &seg.bytes,
                CandidateOrigin::PublishedPrefix,
                &no_lookup,
            );
        }
        return ReplicaSegmentDiff {
            relation: ReplicaSegmentRelation::MatchesOrBehindRemote,
            lines,
            truncate_old: Vec::new(),
            remove_old: Vec::new(),
        };
    }

    let remote_line_set = remote_sorted
        .iter()
        .flat_map(|seg| seg.bytes.split(|&byte| byte == b'\n'))
        .filter(|line| !strip_bytes(line).is_empty())
        .collect();
    if is_segment_prefix(&remote_sorted, &local_sorted) {
        return build_extended_diff(&local_sorted, &remote_sorted, &remote_line_set);
    }

    let remote_map = remote_sorted
        .iter()
        .map(|seg| (seg.file.as_str(), seg.bytes.as_slice()))
        .collect();
    build_diverged_diff(&local_sorted, &remote_map, &remote_line_set)
}

fn is_segment_prefix(shorter: &[&SegmentData], longer: &[&SegmentData]) -> bool {
    let Some((last, rest)) = shorter.split_last() else {
        return true;
    };
    let Some(other) = longer.get(rest.len()) else {
        return false;
    };
    rest == &longer[..rest.len()]
        && last.file == other.file
        && (last.bytes.len() == other.bytes.len()
            || last.bytes.is_empty()
            || last.bytes.ends_with(b"\n"))
        && other.bytes.starts_with(&last.bytes)
}

fn build_extended_diff(
    local: &[&SegmentData],
    remote: &[&SegmentData],
    remote_lines: &BTreeSet<&[u8]>,
) -> ReplicaSegmentDiff {
    let mut lines = Vec::new();
    let mut truncate_old = Vec::new();
    let mut remove_old = Vec::new();

    for (idx, seg) in local.iter().enumerate() {
        let suffix = if let Some(published) = remote.get(idx) {
            let keep = published.bytes.len();
            push_lines(
                &mut lines,
                &seg.file,
                &published.bytes,
                CandidateOrigin::PublishedPrefix,
                remote_lines,
            );
            if keep == seg.bytes.len() {
                continue;
            }
            truncate_old.push(OldSegmentTruncate {
                file: seg.file.clone(),
                keep_len: keep as u64,
                orig_len: seg.bytes.len() as u64,
            });
            &seg.bytes[keep..]
        } else {
            remove_old.push(seg.file.clone());
            &seg.bytes[..]
        };
        push_lines(
            &mut lines,
            &seg.file,
            suffix,
            CandidateOrigin::UnpublishedSuffix,
            remote_lines,
        );
    }

    ReplicaSegmentDiff {
        relation: ReplicaSegmentRelation::LocalExtendsRemote,
        lines,
        truncate_old,
        remove_old,
    }
}

fn build_diverged_diff(
    local: &[&SegmentData],
    remote_map: &BTreeMap<&str, &[u8]>,
    remote_lines: &BTreeSet<&[u8]>,
) -> ReplicaSegmentDiff {
    let mut lines = Vec::new();
    let mut truncate_old = Vec::new();
    let mut remove_old = Vec::new();
    let mut diverged = false;

    for lseg in local {
        if diverged {
            if remote_map.get(lseg.file.as_str()) == Some(&lseg.bytes.as_slice()) {
                push_lines(
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::PublishedPrefix,
                    remote_lines,
                );
            } else {
                push_lines(
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::UnpublishedSuffix,
                    remote_lines,
                );
                remove_old.push(lseg.file.clone());
            }
            continue;
        }
        match remote_map.get(lseg.file.as_str()) {
            Some(&rbytes) if rbytes == lseg.bytes.as_slice() => {
                push_lines(
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::PublishedPrefix,
                    remote_lines,
                );
            }
            Some(&rbytes) => {
                let common = common_whole_line_prefix(&lseg.bytes, rbytes);
                push_lines(
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes[..common],
                    CandidateOrigin::PublishedPrefix,
                    remote_lines,
                );
                push_lines(
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes[common..],
                    CandidateOrigin::UnpublishedSuffix,
                    remote_lines,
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
                    &mut lines,
                    &lseg.file,
                    &lseg.bytes,
                    CandidateOrigin::UnpublishedSuffix,
                    remote_lines,
                );
                remove_old.push(lseg.file.clone());
                diverged = true;
            }
        }
    }

    ReplicaSegmentDiff {
        relation: ReplicaSegmentRelation::Diverged,
        lines,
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
    last_nl
}

fn push_lines(
    out: &mut Vec<CandidateLine>,
    file: &str,
    bytes: &[u8],
    origin: CandidateOrigin,
    remote_lines: &BTreeSet<&[u8]>,
) {
    for raw_line in bytes.split(|&byte| byte == b'\n') {
        if strip_bytes(raw_line).is_empty() {
            continue;
        }
        let matches_remote =
            origin == CandidateOrigin::PublishedPrefix || remote_lines.contains(raw_line);
        out.push(CandidateLine {
            file: file.to_owned(),
            raw: raw_line.to_vec(),
            origin,
            matches_remote,
        });
    }
}
