use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;

use beadroll_git::{Env, Oid, Output};

use super::plumbing::{
    WalkCompleteness, is_corruption_stderr, is_missing_object_stderr, with_c_locale,
};
use super::{DefaultBranch, FIRST_PARENT_WINDOW, NO_FETCH_PRINT};
use crate::error::Error;
use crate::place::lines;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryCompleteness {
    Complete,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryBound {
    WithinWindow,
    ReachedWindowCap { next_seconds: Option<i64> },
}

#[derive(Debug)]
pub struct CommitMessage {
    pub commit: Oid,
    pub seconds: Option<i64>,
    pub message: String,
}

impl CommitMessage {
    pub fn subject(&self) -> &str {
        self.message
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct FirstParentHistory {
    pub commits: Vec<CommitMessage>,
    pub completeness: HistoryCompleteness,
    pub bound: HistoryBound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingEvidence {
    None,
    SawMissingMarker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordIntegrity {
    Clean,
    MalformedRecord,
}

struct ParsedMessages {
    commits: Vec<CommitMessage>,
    missing: MissingEvidence,
    integrity: RecordIntegrity,
}

impl DefaultBranch {
    pub fn first_parent_history(&self) -> Result<Option<FirstParentHistory>, Error> {
        let git = with_c_locale(&self.git)?;
        let Some((tips, tip_completeness)) = self.available_tips(&git)? else {
            return Ok(None);
        };
        let out = run_first_parent(&git, &tips)?;
        let mut parsed = if out.success() {
            if is_corruption_stderr(&out.stderr) {
                return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
            }
            parse_messages(&out.stdout)
        } else {
            salvage_or_fail(&git, &tips, &out)?
        };
        let bound = if parsed.commits.len() > FIRST_PARENT_WINDOW {
            let next_seconds = parsed.commits[FIRST_PARENT_WINDOW].seconds;
            parsed.commits.truncate(FIRST_PARENT_WINDOW);
            HistoryBound::ReachedWindowCap { next_seconds }
        } else {
            HistoryBound::WithinWindow
        };
        let shallow = is_shallow_checked(&git)?;
        let completeness = if tip_completeness == WalkCompleteness::Incomplete
            || parsed.missing == MissingEvidence::SawMissingMarker
            || parsed.integrity == RecordIntegrity::MalformedRecord
            || shallow
        {
            HistoryCompleteness::Incomplete
        } else {
            HistoryCompleteness::Complete
        };
        Ok(Some(FirstParentHistory {
            commits: parsed.commits,
            completeness,
            bound,
        }))
    }
}

fn run_first_parent(git: &Env, tips: &[Oid]) -> Result<Output, Error> {
    let limit = FIRST_PARENT_WINDOW.saturating_add(1);
    let bound = format!("--max-count={limit}");
    let mut walk = vec![
        "rev-list",
        "--first-parent",
        &bound,
        NO_FETCH_PRINT,
        "--no-commit-header",
        "--encoding=UTF-8",
        "--format=%H %ct%x00%B%x00",
    ];
    walk.extend(tips.iter().map(Oid::as_str));
    walk.push("--");
    Ok(git.git(walk).run()?)
}

fn run_no_walk(git: &Env, tip: &Oid) -> Result<Output, Error> {
    Ok(git
        .git([
            "rev-list",
            "--no-walk",
            NO_FETCH_PRINT,
            "--no-commit-header",
            "--encoding=UTF-8",
            "--format=%H %ct%x00%B%x00",
            tip.as_str(),
            "--",
        ])
        .run()?)
}

fn is_shallow_checked(git: &Env) -> Result<bool, Error> {
    let out = git.git(["rev-parse", "--is-shallow-repository"]).run()?;
    if !out.success() {
        return Err(Error::Git(out.failed(&[OsStr::new("rev-parse")])));
    }
    Ok(!lines(&out.stdout).eq([b"false".as_slice()]))
}

fn is_missing_failure(out: &Output, parsed: &ParsedMessages) -> bool {
    !out.killed()
        && !is_corruption_stderr(&out.stderr)
        && (parsed.missing == MissingEvidence::SawMissingMarker
            || is_missing_object_stderr(&out.stderr))
}

fn salvage_or_fail(git: &Env, tips: &[Oid], out: &Output) -> Result<ParsedMessages, Error> {
    let mut partial = parse_messages(&out.stdout);
    if !is_missing_failure(out, &partial) {
        return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
    }
    if tips.len() == 1 {
        recover_boundary_commit(git, &tips[0], out, &mut partial)?;
        partial.missing = MissingEvidence::SawMissingMarker;
        return Ok(partial);
    }
    salvage_per_tip(git, tips)
}

fn salvage_per_tip(git: &Env, tips: &[Oid]) -> Result<ParsedMessages, Error> {
    let mut streams: Vec<VecDeque<CommitMessage>> = Vec::with_capacity(tips.len());
    let mut integrity = RecordIntegrity::Clean;
    for tip in tips {
        let out = run_first_parent(git, std::slice::from_ref(tip))?;
        let mut parsed = parse_messages(&out.stdout);
        if out.success() {
            if is_corruption_stderr(&out.stderr) {
                return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
            }
        } else if !is_missing_failure(&out, &parsed) {
            return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
        } else {
            recover_boundary_commit(git, tip, &out, &mut parsed)?;
        }
        if parsed.integrity == RecordIntegrity::MalformedRecord {
            integrity = RecordIntegrity::MalformedRecord;
        }
        streams.push(VecDeque::from(parsed.commits));
    }
    Ok(ParsedMessages {
        commits: merge_tip_streams(streams),
        missing: MissingEvidence::SawMissingMarker,
        integrity,
    })
}

fn recover_boundary_commit(
    git: &Env,
    tip: &Oid,
    out: &Output,
    partial: &mut ParsedMessages,
) -> Result<(), Error> {
    let target = if partial.commits.is_empty() {
        Some(tip.clone())
    } else {
        failed_traversal_commit(&out.stderr)
            .filter(|oid| partial.commits.iter().all(|seen| seen.commit != *oid))
    };
    let Some(oid) = target else {
        return Ok(());
    };
    let single = run_no_walk(git, &oid)?;
    let parsed = parse_messages(&single.stdout);
    if single.success() {
        if is_corruption_stderr(&single.stderr) {
            return Err(Error::Git(single.failed(&[OsStr::new("rev-list")])));
        }
        if parsed.integrity == RecordIntegrity::MalformedRecord {
            partial.integrity = RecordIntegrity::MalformedRecord;
        }
        partial.commits.extend(parsed.commits);
    } else if !is_missing_failure(&single, &parsed) {
        return Err(Error::Git(single.failed(&[OsStr::new("rev-list")])));
    }
    Ok(())
}

fn failed_traversal_commit(stderr: &[u8]) -> Option<Oid> {
    let text = String::from_utf8_lossy(stderr);
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let needle = "failed to traverse parents of commit ";
        if let Some(pos) = lower.find(needle) {
            let tail = line[pos + needle.len()..].trim();
            if let Some(oid) = tail.split_whitespace().next().and_then(Oid::parse) {
                return Some(oid);
            }
        }
    }
    None
}

fn merge_tip_streams(mut streams: Vec<VecDeque<CommitMessage>>) -> Vec<CommitMessage> {
    let mut merged = Vec::new();
    let mut seen: HashSet<Oid> = HashSet::new();
    loop {
        let ready = |idx: usize, oid: &Oid| {
            !streams.iter().enumerate().any(|(other_idx, stream)| {
                other_idx != idx && stream.iter().skip(1).any(|later| later.commit == *oid)
            })
        };
        let best = streams
            .iter()
            .enumerate()
            .filter_map(|(idx, stream)| {
                let front = stream.front()?;
                ready(idx, &front.commit).then_some((idx, front.seconds))
            })
            .max_by(|(a_idx, a_sec), (b_idx, b_sec)| {
                a_sec.cmp(b_sec).then_with(|| b_idx.cmp(a_idx))
            })
            .or_else(|| {
                streams
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, stream)| stream.front().map(|c| (idx, c.seconds)))
                    .max_by(|(a_idx, a_sec), (b_idx, b_sec)| {
                        a_sec.cmp(b_sec).then_with(|| b_idx.cmp(a_idx))
                    })
            });
        let Some((idx, _)) = best else {
            break;
        };
        if let Some(commit) = streams[idx].pop_front()
            && seen.insert(commit.commit.clone())
        {
            merged.push(commit);
        }
    }
    merged
}

fn parse_messages(output: &[u8]) -> ParsedMessages {
    let mut commits = Vec::new();
    let mut fields = output.split(|&byte| byte == 0);
    let mut missing = MissingEvidence::None;
    let mut integrity = RecordIntegrity::Clean;
    while let Some(raw_header) = fields.next() {
        let (header, seen_missing) = strip_missing_lines(raw_header);
        if seen_missing == MissingEvidence::SawMissingMarker {
            missing = MissingEvidence::SawMissingMarker;
        }
        if header.is_empty() {
            continue;
        }
        let Some(message) = fields.next() else {
            integrity = RecordIntegrity::MalformedRecord;
            break;
        };
        let Some((commit, seconds)) = parse_header(header) else {
            integrity = RecordIntegrity::MalformedRecord;
            continue;
        };
        commits.push(CommitMessage {
            commit,
            seconds,
            message: String::from_utf8_lossy(message).into_owned(),
        });
    }
    ParsedMessages {
        commits,
        missing,
        integrity,
    }
}

fn strip_missing_lines(chunk: &[u8]) -> (&[u8], MissingEvidence) {
    let mut rest = chunk.trim_ascii_start();
    let mut missing = MissingEvidence::None;
    // Git emits missing object IDs as ?<oid> lines without NUL terminators.
    while rest.starts_with(b"?") {
        missing = MissingEvidence::SawMissingMarker;
        match rest.iter().position(|&b| b == b'\n') {
            Some(nl) => rest = rest[nl + 1..].trim_ascii_start(),
            None => return (&[], missing),
        }
    }
    (rest.trim_ascii_end(), missing)
}

fn parse_header(header: &[u8]) -> Option<(Oid, Option<i64>)> {
    let text = std::str::from_utf8(header).ok()?;
    let (hex, seconds) = match text.split_once(' ') {
        Some((hex, sec)) => (hex, sec.trim().parse::<i64>().ok()),
        None => (text, None),
    };
    Some((Oid::parse(hex)?, seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_objects_are_distinct_from_body_lines_and_empty_messages() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let data = format!("{a} 1\0\n  Subject  \n\n?{b}\n\0\n{b} 2\0\0\n");
        let parsed = parse_messages(data.as_bytes());
        assert_eq!(parsed.missing, MissingEvidence::None);
        assert_eq!(parsed.integrity, RecordIntegrity::Clean);
        assert_eq!(parsed.commits.len(), 2);
        assert_eq!(parsed.commits[0].subject(), "Subject");
        assert!(parsed.commits[0].message.ends_with(&format!("?{b}\n")));
        assert_eq!(parsed.commits[1].subject(), "");
        let trailing_missing = parse_messages(format!("{data}?{c}\n").as_bytes());
        assert_eq!(trailing_missing.missing, MissingEvidence::SawMissingMarker);
        assert_eq!(trailing_missing.commits.len(), 2);
        let midstream_missing =
            parse_messages(format!("{a} 1\0First\0\n?{c}\n{b} 2\0Second\0\n").as_bytes());
        assert_eq!(midstream_missing.missing, MissingEvidence::SawMissingMarker);
        assert_eq!(midstream_missing.commits.len(), 2);
        assert_eq!(midstream_missing.commits[0].subject(), "First");
        assert_eq!(midstream_missing.commits[1].subject(), "Second");
    }

    #[test]
    fn missing_or_negative_timestamps_preserve_commit_messages() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let parsed = parse_messages(
            format!(
                "{a} -86400\0Pre-epoch\0\n{b} \0No date\0\nnot-an-oid 5\0Bad\0\n{c} 5\0Valid\0\n"
            )
            .as_bytes(),
        );
        assert_eq!(parsed.missing, MissingEvidence::None);
        assert_eq!(parsed.integrity, RecordIntegrity::MalformedRecord);
        assert_eq!(parsed.commits.len(), 3);
        assert_eq!(parsed.commits[0].seconds, Some(-86_400));
        assert_eq!(parsed.commits[1].seconds, None);
        assert_eq!(parsed.commits[1].subject(), "No date");
        assert_eq!(parsed.commits[2].seconds, Some(5));
        assert_eq!(parsed.commits[2].subject(), "Valid");
    }

    #[test]
    fn tip_stream_merge_preserves_ancestry_order_under_clock_skew() {
        let make = |ch: &str, seconds: i64| CommitMessage {
            commit: Oid::parse(&ch.repeat(40)).unwrap(),
            seconds: Some(seconds),
            message: ch.to_owned(),
        };
        let stream_a = VecDeque::from([make("a", 100), make("b", 500)]);
        let stream_b = VecDeque::from([make("c", 200)]);
        let merged = merge_tip_streams(vec![stream_a, stream_b]);
        let subjects: Vec<_> = merged.iter().map(CommitMessage::subject).collect();
        assert_eq!(subjects, ["c", "a", "b"]);

        let overlapping_child = VecDeque::from([make("a", 100), make("b", 500)]);
        let overlapping_parent = VecDeque::from([make("b", 500)]);
        let merged = merge_tip_streams(vec![overlapping_parent, overlapping_child]);
        let subjects: Vec<_> = merged.iter().map(CommitMessage::subject).collect();
        assert_eq!(subjects, ["a", "b"]);
    }
}
