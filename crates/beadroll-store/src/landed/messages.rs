use beadroll_git::Oid;

use super::{DefaultBranch, FIRST_PARENT_WINDOW, NO_FETCH_PRINT};
use crate::error::Error;

#[derive(Debug)]
pub struct CommitMessage {
    pub commit: Oid,
    pub seconds: u64,
    pub message: String,
}

impl CommitMessage {
    pub fn subject(&self) -> &str {
        self.message
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct FirstParentHistory {
    pub commits: Vec<CommitMessage>,
    pub incomplete: bool,
}

impl DefaultBranch {
    pub fn first_parent_history(&self) -> Result<Option<FirstParentHistory>, Error> {
        let Some(snapshot) = self.snapshot()? else {
            return Ok(None);
        };
        let bound = format!("--max-count={FIRST_PARENT_WINDOW}");
        let mut walk = vec![
            "rev-list",
            "--first-parent",
            &bound,
            NO_FETCH_PRINT,
            "--no-commit-header",
            "--encoding=UTF-8",
            "--format=%H %ct%x00%B%x00",
        ];
        walk.extend(snapshot.tips.iter().map(Oid::as_str));
        walk.push("--");
        let out = self.git.git(walk).run()?;
        if !out.success() {
            return Ok(None);
        }
        let mut history = parse_messages(&out.stdout);
        history.incomplete |= !self.whole_history()?;
        Ok(Some(history))
    }
}

fn parse_messages(output: &[u8]) -> FirstParentHistory {
    let mut commits = Vec::new();
    let mut fields = output.split(|&byte| byte == 0);
    let mut incomplete = false;
    while let Some(header) = fields.next() {
        let header = header.trim_ascii();
        if header.is_empty() {
            break;
        }
        // Git appends missing object IDs as ?<oid> lines after the formatted commits.
        let Some((commit, seconds)) = parse_header(header) else {
            incomplete = true;
            break;
        };
        let Some(message) = fields.next() else {
            incomplete = true;
            break;
        };
        commits.push(CommitMessage {
            commit,
            seconds,
            message: String::from_utf8_lossy(message).into_owned(),
        });
    }
    FirstParentHistory {
        commits,
        incomplete,
    }
}

fn parse_header(header: &[u8]) -> Option<(Oid, u64)> {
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
        let data = format!("{a} 1\0\nSubject\n\n?{b}\n\0\n{b} 2\0\0\n");
        let history = parse_messages(data.as_bytes());
        assert!(!history.incomplete);
        assert_eq!(history.commits.len(), 2);
        assert_eq!(history.commits[0].subject(), "Subject");
        assert!(history.commits[0].message.ends_with(&format!("?{b}\n")));
        assert_eq!(history.commits[1].subject(), "");
        let missing = parse_messages(format!("{data}?{}\n", "c".repeat(40)).as_bytes());
        assert!(missing.incomplete);
        assert_eq!(missing.commits.len(), 2);
    }
}
