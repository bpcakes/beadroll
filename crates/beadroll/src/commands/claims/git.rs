use beadroll_core::json::{Fields, Value};
use beadroll_store::{ClaimGitStatus, DefaultRefInfo};

use crate::commands::{Line, Tone};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClaimPlace {
    Branched,
    Detached,
}

pub(super) struct ClaimGitView {
    pub(super) status: ClaimGitStatus,
    pub(super) commit: Option<String>,
}

impl ClaimGitView {
    pub(super) fn into_value(self) -> Value {
        let mut fields = match self.status {
            ClaimGitStatus::Landed {
                merge_commit,
                ahead,
            } => Fields::new()
                .with("status", "landed")
                .with_some("merge_commit", merge_commit)
                .with_some("ahead", ahead.map(u64_to_i64)),
            ClaimGitStatus::Ahead { commits, ref_name } => Fields::new()
                .with("status", "ahead")
                .with("commits", u64_to_i64(commits))
                .with_some("ref", ref_name),
            ClaimGitStatus::OnBase { ref_name } => Fields::new()
                .with("status", "on_base")
                .with_some("ref", ref_name),
            ClaimGitStatus::NotLocal => Fields::new().with("status", "not_local"),
            ClaimGitStatus::DefaultBranch => Fields::new().with("status", "default_branch"),
            ClaimGitStatus::Unknown => Fields::new().with("status", "unknown"),
        };
        fields = fields.with_some("commit", self.commit);
        fields.into_value()
    }

    pub(super) fn append_human(&self, line: &mut Line, place: ClaimPlace) {
        match &self.status {
            ClaimGitStatus::Landed {
                merge_commit,
                ahead,
            } => {
                let mut text = match merge_commit {
                    Some(sha) => format!("  landed ({})", short_sha(sha)),
                    None => "  landed".to_owned(),
                };
                if let Some(count) = ahead {
                    text.push_str(&format!(", +{count} local"));
                }
                line.push(Tone::Warning, text);
            }
            ClaimGitStatus::Ahead { commits, .. } => {
                line.push(Tone::Active, format!("  ahead {commits}"));
            }
            ClaimGitStatus::OnBase { .. } => {
                line.push(Tone::Dim, "  0 ahead");
            }
            ClaimGitStatus::NotLocal => {
                let text = match place {
                    ClaimPlace::Branched => "  branch not local",
                    ClaimPlace::Detached => "  commit not local",
                };
                line.push(Tone::Dim, text);
            }
            ClaimGitStatus::Unknown => {
                line.push(Tone::Dim, "  git status unknown");
            }
            ClaimGitStatus::DefaultBranch => {}
        }
    }
}

pub(super) fn git_info_value(info: DefaultRefInfo) -> Value {
    Fields::new()
        .with("default_branch", info.default_branch)
        .with("ref", info.ref_name)
        .with("commit", info.commit)
        .into_value()
}

pub(super) fn git_footer_line(info: &DefaultRefInfo) -> Line {
    Line::toned(
        Tone::Dim,
        format!(
            "(git: {} {}, local refs only)",
            crate::cli::visible(&info.ref_name),
            short_sha(&info.commit)
        ),
    )
}

pub(super) fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn u64_to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
