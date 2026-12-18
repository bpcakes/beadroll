mod branch;
mod match_keys;

use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::repr_str;
use beadroll_core::time::{parse_timestamp_nanos, utc_stamp_signed};
use beadroll_store::{
    CommitMessage, DefaultBranch, FIRST_PARENT_WINDOW, FirstParentHistory, HistoryBound,
    HistoryCompleteness,
};

use self::match_keys::{KeyHit, KeyIndex, KeyResolution};
use super::{Context, Failure, Line, Reply, Tone, first, row, say_not_shown};
use crate::commands::text;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyMatch {
    FullOnly,
    IncludeShort,
}

#[derive(Clone, Copy, PartialEq, Eq)]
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

    fn rank(self) -> u8 {
        match self {
            Self::FullKey => 0,
            Self::BranchName => 1,
        }
    }
}

struct Reference<'a> {
    issue: &'a Issue,
    commit: &'a CommitMessage,
    kind: MatchKind,
    resolution: KeyResolution<'a>,
}

struct ScanResult<'a> {
    matches: Vec<Reference<'a>>,
    commits_scanned: usize,
}

pub(crate) fn landed(
    ctx: &Context<'_>,
    since: Option<&OsStr>,
    limit: Option<&Int>,
    mode: KeyMatch,
) -> Result<Reply, Failure> {
    let since = since.map(parse_since).transpose()?;
    let st = ctx.tracker_outline()?;
    let default = DefaultBranch::find_checked(&ctx.ws.settings)?;
    let history = default
        .as_ref()
        .map(DefaultBranch::first_parent_history)
        .transpose()?
        .flatten();
    let commits = history.as_ref().map_or(&[][..], |h| h.commits.as_slice());
    let incomplete = history
        .as_ref()
        .is_none_or(|h| h.completeness == HistoryCompleteness::Incomplete);
    let window_truncated = is_window_truncated(history.as_ref(), since);
    let index = KeyIndex::build(&st);
    let scan = references(&st, &index, commits, since, mode);
    let total = scan.matches.len();
    let (shown, omitted) = first(scan.matches, limit.unwrap_or(&Int::from(0)));
    let (mut lines, rows) = render_matches(&st, shown);
    say_not_shown(&mut lines, rows.len(), omitted, "issue", "issues");
    if history.is_none() {
        lines.push("No default branch history available locally.".into());
    } else if incomplete {
        lines.push(Line::toned(
            Tone::Warning,
            "Local history is incomplete. Some references may be missing.",
        ));
    }
    if window_truncated {
        lines.push(Line::toned(
            Tone::Warning,
            format!(
                "Reached the {FIRST_PARENT_WINDOW}-commit first-parent window. Older references \
                 may not be shown."
            ),
        ));
    }
    if !rows.is_empty() {
        lines.push("Verify each issue's acceptance criteria before closing it.".into());
    } else if !incomplete && !window_truncated {
        lines.push("No open or in-progress issues referenced by merged commits.".into());
    }
    let report = Fields::new()
        .with_some("default_branch", default.as_ref().map(DefaultBranch::name))
        .with("commits_scanned", scan.commits_scanned as i64)
        .with("history_incomplete", incomplete)
        .with("history_truncated", window_truncated)
        .with("count", rows.len() as i64)
        .with("total", total as i64)
        .with("has_more", omitted > 0)
        .with("issues", rows)
        .into_value();
    Ok(Reply::new(report, lines).answered_from(st))
}

fn render_matches(st: &State, shown: Vec<Reference<'_>>) -> (Vec<Line>, Vec<Value>) {
    let mut lines = Vec::new();
    let mut rows = Vec::new();
    for Reference {
        issue,
        commit,
        kind,
        resolution,
    } in shown
    {
        let date = commit.seconds.map(utc_stamp_signed);
        let date_display = date.as_deref().unwrap_or("unknown date");
        let subject = commit.subject();
        lines.push(row(st, issue));
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "  referenced by a merged commit {}  {date_display}  [{}]  {subject}",
                commit.commit,
                kind.as_str(),
            ),
        ));
        let (matched_key, ambiguous) = match resolution {
            KeyResolution::Direct => (None, None),
            KeyResolution::Renamed { matched_key } => {
                lines.push(Line::toned(
                    Tone::Dim,
                    format!(
                        "  matched historical key {matched_key}, renumbered to {}",
                        issue.key()
                    ),
                ));
                (Some(matched_key.to_owned()), None)
            }
            KeyResolution::AmbiguousRename { matched_key } => {
                lines.push(Line::toned(
                    Tone::Warning,
                    format!(
                        "  key {matched_key} was renumbered during sync; verify which issue this \
                         commit refers to"
                    ),
                ));
                (Some(matched_key.to_owned()), Some(true))
            }
            KeyResolution::AmbiguousCase { matched_key } => {
                lines.push(Line::toned(
                    Tone::Warning,
                    format!(
                        "  key {matched_key} matches multiple keys differing only by case; verify \
                         which issue this commit refers to"
                    ),
                ));
                (Some(matched_key.into_owned()), Some(true))
            }
        };
        rows.push(
            st.brief(issue)
                .into_fields()
                .with("commit", commit.commit.as_str())
                .with_some("commit_date", date)
                .with("subject", subject)
                .with("match_kind", kind.as_str())
                .with_some("matched_key", matched_key)
                .with_some("ambiguous", ambiguous)
                .into_value(),
        );
    }
    (lines, rows)
}

fn parse_since(raw: &OsStr) -> Result<i128, Failure> {
    let value = text(raw)?;
    parse_timestamp_nanos(&value).ok_or_else(|| {
        Failure::new(
            Code::Validation,
            format!(
                "--since takes an ISO-8601 date or timestamp, such as 2026-10-09 or \
                 2026-10-09T12:00:00Z, not {}",
                repr_str(&value)
            ),
        )
    })
}

fn references<'a>(
    st: &'a State,
    index: &'a KeyIndex,
    commits: &'a [CommitMessage],
    since: Option<i128>,
    mode: KeyMatch,
) -> ScanResult<'a> {
    let mut seen: BTreeMap<&'a str, (usize, Reference<'a>)> = BTreeMap::new();
    let mut commits_scanned = 0usize;
    for (position, commit) in commits.iter().enumerate() {
        if since.is_some_and(|cut| {
            commit
                .seconds
                .is_none_or(|sec| i128::from(sec) * 1_000_000_000 < cut)
        }) {
            continue;
        }
        commits_scanned += 1;
        let mut record = |hit: KeyHit<'a>, kind: MatchKind| {
            let Some(issue) = st.issue(hit.uid) else {
                return;
            };
            if !matches!(issue.status(), status::OPEN | status::IN_PROGRESS) {
                return;
            }
            let candidate = Reference {
                issue,
                commit,
                kind,
                resolution: hit.resolution,
            };
            match seen.get_mut(issue.key()) {
                None => {
                    seen.insert(issue.key(), (position, candidate));
                }
                Some((existing_pos, existing)) if *existing_pos == position => {
                    let better = (candidate.kind.rank(), candidate.resolution.rank())
                        < (existing.kind.rank(), existing.resolution.rank());
                    if better {
                        *existing = candidate;
                    }
                }
                Some(_) => {}
            }
        };
        for hit in index.full_key_hits(&commit.message) {
            record(hit, MatchKind::FullKey);
        }
        for hit in index.branch_full_key_hits(commit.subject()) {
            record(hit, MatchKind::FullKey);
        }
        if mode == KeyMatch::IncludeShort {
            for hit in index.branch_short_hits(commit.subject()) {
                record(hit, MatchKind::BranchName);
            }
        }
    }
    let mut matches: Vec<_> = seen.into_values().collect();
    matches.sort_by_key(|(position, _)| *position);
    ScanResult {
        matches: matches.into_iter().map(|(_, item)| item).collect(),
        commits_scanned,
    }
}

fn is_window_truncated(history: Option<&FirstParentHistory>, since: Option<i128>) -> bool {
    let Some(history) = history else {
        return false;
    };
    let HistoryBound::ReachedWindowCap { next_seconds } = history.bound else {
        return false;
    };
    let Some(cut) = since else {
        return true;
    };
    next_seconds.is_none_or(|sec| i128::from(sec) * 1_000_000_000 >= cut)
}

#[cfg(test)]
mod tests {
    use beadroll_git::Oid;

    use super::*;

    #[test]
    fn window_truncation_uses_the_first_dropped_commit_timestamp() {
        let oid = Oid::parse(&"a".repeat(40)).unwrap();
        let make = |bound| FirstParentHistory {
            commits: vec![CommitMessage {
                commit: oid.clone(),
                seconds: Some(1_000),
                message: String::new(),
            }],
            completeness: HistoryCompleteness::Complete,
            bound,
        };
        let within = make(HistoryBound::WithinWindow);
        let dropped_older = make(HistoryBound::ReachedWindowCap {
            next_seconds: Some(900),
        });
        let dropped_skewed_newer = make(HistoryBound::ReachedWindowCap {
            next_seconds: Some(1_200),
        });
        let dropped_dateless = make(HistoryBound::ReachedWindowCap { next_seconds: None });
        assert!(!is_window_truncated(None, None));
        assert!(!is_window_truncated(Some(&within), None));
        assert!(is_window_truncated(Some(&dropped_older), None));
        assert!(!is_window_truncated(
            Some(&dropped_older),
            Some(1_000 * 1_000_000_000)
        ));
        assert!(is_window_truncated(
            Some(&dropped_older),
            Some(900 * 1_000_000_000)
        ));
        assert!(is_window_truncated(
            Some(&dropped_skewed_newer),
            Some(1_100 * 1_000_000_000)
        ));
        assert!(is_window_truncated(
            Some(&dropped_dateless),
            Some(2_000 * 1_000_000_000)
        ));
    }
}
