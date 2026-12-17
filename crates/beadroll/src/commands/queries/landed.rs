use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::json::{Fields, Int};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::is_ascii_digits;
use beadroll_core::time::{parse_timestamp_nanos, utc_stamp};
use beadroll_store::{CommitMessage, DefaultBranch};

use super::{Context, Failure, Line, Reply, Tone, first, row, say_not_shown};
use crate::commands::text;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyMatch {
    FullOnly,
    IncludeShort,
}

#[derive(Clone, Copy)]
enum MatchKind {
    FullKey,
    BranchName,
}

impl MatchKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::FullKey => "full_key",
            Self::BranchName => "branch_name",
        }
    }
}

struct Reference<'a> {
    issue: &'a Issue,
    commit: &'a CommitMessage,
    kind: MatchKind,
}

pub(crate) fn landed(
    ctx: &Context<'_>,
    since: Option<&OsStr>,
    limit: Option<&Int>,
    mode: KeyMatch,
) -> Result<Reply, Failure> {
    let since = since.map(parse_since).transpose()?;
    let st = ctx.tracker_outline()?;
    let default = DefaultBranch::find(&ctx.ws.settings)?;
    let history = default
        .as_ref()
        .map(DefaultBranch::first_parent_history)
        .transpose()?
        .flatten();
    let commits = history.as_ref().map_or(&[][..], |h| h.commits.as_slice());
    let incomplete = history.as_ref().is_none_or(|h| h.incomplete);
    let matches = references(&st, commits, since, mode);
    let (shown, omitted) = first(matches, limit.unwrap_or(&Int::from(0)));
    let mut lines = Vec::new();
    let mut rows = Vec::new();
    for Reference {
        issue,
        commit,
        kind,
    } in shown
    {
        let date = utc_stamp(commit.seconds);
        let subject = commit.subject();
        lines.push(row(&st, issue));
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "  referenced by a merged commit {}  {date}  [{}]  {subject}",
                commit.commit,
                kind.as_str(),
            ),
        ));
        rows.push(
            st.brief(issue)
                .into_fields()
                .with("commit", commit.commit.as_str())
                .with("commit_date", date)
                .with("subject", subject)
                .with("match_kind", kind.as_str())
                .into_value(),
        );
    }
    say_not_shown(&mut lines, rows.len(), omitted, "issue", "issues");
    if history.is_none() {
        lines.push("No default branch history available locally.".into());
    } else if incomplete {
        lines.push(Line::toned(
            Tone::Warning,
            "Local history is incomplete. Some references may be missing.",
        ));
    }
    if !rows.is_empty() {
        lines.push("Verify each issue's acceptance criteria before closing it.".into());
    } else if !incomplete {
        lines.push("No open or in-progress issues referenced by merged commits.".into());
    }
    let report = Fields::new()
        .with_some("default_branch", default.as_ref().map(DefaultBranch::name))
        .with("commits_scanned", commits.len() as i64)
        .with("history_incomplete", incomplete)
        .with("count", rows.len() as i64)
        .with("issues", rows)
        .into_value();
    Ok(Reply::new(report, lines).answered_from(st))
}

fn parse_since(raw: &OsStr) -> Result<i128, Failure> {
    parse_timestamp_nanos(&text(raw)?).ok_or_else(|| {
        Failure::new(Code::Validation, "--since takes an ISO-8601 date or timestamp, such as 2026-10-09 or 2026-10-09T12:00:00Z")
    })
}

fn references<'a>(
    st: &'a State,
    commits: &'a [CommitMessage],
    since: Option<i128>,
    mode: KeyMatch,
) -> Vec<Reference<'a>> {
    let prefix = format!("{}-", st.key_prefix());
    let mut seen = BTreeMap::new();
    for (position, commit) in commits.iter().enumerate() {
        if since.is_some_and(|cut| i128::from(commit.seconds) * 1_000_000_000 < cut) {
            continue;
        }
        let mut record = |key: &str, kind| {
            if let Some(uid) = st.keys().get(key)
                && let Some(issue) = st.issue(*uid)
                && matches!(issue.status(), status::OPEN | status::IN_PROGRESS)
            {
                seen.entry(issue.key()).or_insert((
                    position,
                    Reference {
                        issue,
                        commit,
                        kind,
                    },
                ));
            }
        };
        for key in full_keys(&commit.message, &prefix) {
            record(key, MatchKind::FullKey);
        }
        if mode == KeyMatch::IncludeShort
            && let Some(short) = branch_key(commit.subject())
        {
            record(&format!("{prefix}{short}"), MatchKind::BranchName);
        }
    }
    let mut matches: Vec<_> = seen.into_values().collect();
    matches.sort_by_key(|(position, _)| *position);
    matches.into_iter().map(|(_, item)| item).collect()
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn full_keys<'a>(message: &'a str, prefix: &str) -> impl Iterator<Item = &'a str> {
    message.match_indices(prefix).filter_map(move |(start, _)| {
        if message[..start].ends_with(word) {
            return None;
        }
        let suffix = &message[start + prefix.len()..];
        let end = suffix
            .find(|c| !word(c) && c != '.')
            .unwrap_or(suffix.len());
        let id = suffix[..end].trim_end_matches('.');
        (!id.is_empty()).then(|| &message[start..start + prefix.len() + id.len()])
    })
}

fn branch_key(subject: &str) -> Option<&str> {
    let branch = if let Some(rest) = subject.strip_prefix("Merge pull request #") {
        let (number, source) = rest.split_once(" from ")?;
        let (owner, branch) = source.split_once('/')?;
        if !is_ascii_digits(number) || owner.is_empty() || owner.contains(char::is_whitespace) {
            return None;
        }
        branch
    } else {
        let rest = subject.strip_prefix("Merge branch '")?;
        let (branch, tail) = rest.split_once('\'')?;
        if !tail.is_empty() && !tail.starts_with(" into ") {
            return None;
        }
        branch
    };
    if branch.contains(char::is_whitespace) {
        return None;
    }
    let (short, slug) = branch.rsplit('/').next()?.split_once('-')?;
    let mut parts = short.split('.');
    let root = parts.next()?;
    (root.len() >= 4
        && root.bytes().all(|b| b.is_ascii_alphanumeric())
        && parts.all(is_ascii_digits)
        && !slug.is_empty())
    .then_some(short)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_keys_keep_dotted_children_and_respect_word_boundaries() {
        let message =
            "éex-ab12 _ex-ab12 xex-ab12 (ex-ab12.1), ex-ab123 ex-ab12_x ex-ab12.1.2.\nex-ab12!";
        assert_eq!(
            full_keys(message, "ex-").collect::<Vec<_>>(),
            [
                "ex-ab12.1",
                "ex-ab123",
                "ex-ab12_x",
                "ex-ab12.1.2",
                "ex-ab12"
            ]
        );
    }

    #[test]
    fn short_keys_require_a_structured_source_branch_with_a_slug() {
        assert_eq!(
            branch_key("Merge branch 'fix/ab12.1-task' into main"),
            Some("ab12.1")
        );
        assert_eq!(
            branch_key("Merge pull request #15 from org/feat/ab12-task"),
            Some("ab12")
        );
        for subject in [
            "ab12-task",
            "Merge branch 'fix/ab12'",
            "Merge branch 'ab12-'",
            "Merge branch 'ab1-task'",
            "Merge branch 'ab12-task/other'",
            "Merge branch 'ab12-task' and more",
            "Merge branch 'nope' into ab12-task",
            "Merge pull request #abc from org/ab12-task",
            "Merge pull request #1 from org/ab12-task extra",
        ] {
            assert_eq!(branch_key(subject), None, "{subject}");
        }
    }
}
