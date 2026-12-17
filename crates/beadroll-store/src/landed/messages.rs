use std::ffi::OsStr;

use beadroll_git::{Oid, Output};

use super::plumbing::WalkCompleteness;
use super::{DefaultBranch, FIRST_PARENT_WINDOW, NO_FETCH_PRINT};
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryCompleteness {
    Complete,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryBound {
    WithinWindow,
    ReachedWindowCap,
}

#[derive(Debug)]
pub struct CommitMessage {
    pub commit: Oid,
    pub seconds: i64,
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

impl DefaultBranch {
    pub fn first_parent_history(&self) -> Result<Option<FirstParentHistory>, Error> {
        let Some((tips, tip_completeness)) = self.available_tips()? else {
            return Ok(None);
        };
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
        let out = self.git.git(walk).run()?;
        let mut history = if out.success() {
            parse_messages(&out.stdout)
        } else {
            salvage_or_fail(&out)?
        };
        if history.commits.len() > FIRST_PARENT_WINDOW {
            history.commits.truncate(FIRST_PARENT_WINDOW);
            history.bound = HistoryBound::ReachedWindowCap;
        }
        if tip_completeness == WalkCompleteness::Incomplete || !self.whole_history()? {
            history.completeness = HistoryCompleteness::Incomplete;
        }
        Ok(Some(history))
    }
}

fn salvage_or_fail(out: &Output) -> Result<FirstParentHistory, Error> {
    if out.killed() {
        return Err(Error::Git(out.failed(&[OsStr::new("rev-list")])));
    }
    let mut partial = parse_messages(&out.stdout);
    if partial.completeness == HistoryCompleteness::Incomplete
        || is_missing_object_stderr(&out.stderr, partial.commits.len())
    {
        partial.completeness = HistoryCompleteness::Incomplete;
        return Ok(partial);
    }
    Err(Error::Git(out.failed(&[OsStr::new("rev-list")])))
}

fn is_missing_object_stderr(stderr: &[u8], parsed_commits: usize) -> bool {
    let lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    lower.contains("promisor")
        || lower.contains("lazy fetch")
        || lower.contains("missing commit")
        || lower.contains("missing object")
        || (parsed_commits > 0 && lower.contains("bad object"))
}

fn parse_messages(output: &[u8]) -> FirstParentHistory {
    let mut commits = Vec::new();
    let mut fields = output.split(|&byte| byte == 0);
    let mut completeness = HistoryCompleteness::Complete;
    while let Some(raw_header) = fields.next() {
        let (header, seen_missing) = strip_missing_lines(raw_header);
        if seen_missing == HistoryCompleteness::Incomplete {
            completeness = HistoryCompleteness::Incomplete;
        }
        if header.is_empty() {
            continue;
        }
        let Some(message) = fields.next() else {
            completeness = HistoryCompleteness::Incomplete;
            break;
        };
        let Some((commit, seconds)) = parse_header(header) else {
            completeness = HistoryCompleteness::Incomplete;
            continue;
        };
        commits.push(CommitMessage {
            commit,
            seconds,
            message: String::from_utf8_lossy(message).into_owned(),
        });
    }
    FirstParentHistory {
        commits,
        completeness,
        bound: HistoryBound::WithinWindow,
    }
}

fn strip_missing_lines(chunk: &[u8]) -> (&[u8], HistoryCompleteness) {
    let mut rest = chunk.trim_ascii_start();
    let mut completeness = HistoryCompleteness::Complete;
    // Git emits missing object IDs as ?<oid> lines without NUL terminators.
    while rest.starts_with(b"?") {
        completeness = HistoryCompleteness::Incomplete;
        match rest.iter().position(|&b| b == b'\n') {
            Some(nl) => rest = rest[nl + 1..].trim_ascii_start(),
            None => return (&[], completeness),
        }
    }
    (rest.trim_ascii_end(), completeness)
}

fn parse_header(header: &[u8]) -> Option<(Oid, i64)> {
    let (hex, seconds) = std::str::from_utf8(header).ok()?.split_once(' ')?;
    Some((Oid::parse(hex)?, seconds.parse().ok()?))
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
        let history = parse_messages(data.as_bytes());
        assert_eq!(history.completeness, HistoryCompleteness::Complete);
        assert_eq!(history.commits.len(), 2);
        assert_eq!(history.commits[0].subject(), "Subject");
        assert!(history.commits[0].message.ends_with(&format!("?{b}\n")));
        assert_eq!(history.commits[1].subject(), "");
        let trailing_missing = parse_messages(format!("{data}?{c}\n").as_bytes());
        assert_eq!(
            trailing_missing.completeness,
            HistoryCompleteness::Incomplete
        );
        assert_eq!(trailing_missing.commits.len(), 2);
        let midstream_missing =
            parse_messages(format!("{a} 1\0First\0\n?{c}\n{b} 2\0Second\0\n").as_bytes());
        assert_eq!(
            midstream_missing.completeness,
            HistoryCompleteness::Incomplete
        );
        assert_eq!(midstream_missing.commits.len(), 2);
        assert_eq!(midstream_missing.commits[0].subject(), "First");
        assert_eq!(midstream_missing.commits[1].subject(), "Second");
    }

    #[test]
    fn negative_and_malformed_timestamps_do_not_drop_following_commits() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let pre_epoch = parse_messages(format!("{a} -86400\0Before epoch\0\n").as_bytes());
        assert_eq!(pre_epoch.completeness, HistoryCompleteness::Complete);
        assert_eq!(pre_epoch.commits.len(), 1);
        assert_eq!(pre_epoch.commits[0].seconds, -86_400);
        let with_bad =
            parse_messages(format!("{a} 10\0First\0\n{b} \0Broken\0\n{c} 5\0Third\0\n").as_bytes());
        assert_eq!(with_bad.completeness, HistoryCompleteness::Incomplete);
        assert_eq!(with_bad.commits.len(), 2);
        assert_eq!(with_bad.commits[0].subject(), "First");
        assert_eq!(with_bad.commits[1].subject(), "Third");
    }
}
