use beadroll_core::event::Field;
use beadroll_core::json::{Fields, Value};

use super::super::select::{acceptance_candidates, lacks_acceptance};
use super::super::{Context, Failure, Reply};

struct LintFinding {
    id: String,
    title: Value,
    problem: &'static str,
}

impl From<LintFinding> for Value {
    fn from(finding: LintFinding) -> Value {
        Fields::new()
            .with("id", finding.id)
            .with("title", finding.title)
            .with("problem", finding.problem)
            .into_value()
    }
}

pub(crate) fn lint(ctx: &Context<'_>) -> Result<Reply, Failure> {
    let (st, candidate_uids) = ctx.select_issues(|st| Ok(acceptance_candidates(st, None)))?;
    let mut missing = Vec::new();
    for uid in candidate_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let issue = issue.hydrated()?;
        if lacks_acceptance(issue) {
            missing.push(issue);
        }
    }
    missing.sort_by(|a, b| a.key().cmp(b.key()));
    let problem = "missing acceptance criteria";
    let findings: Vec<LintFinding> = missing
        .iter()
        .map(|issue| LintFinding {
            id: issue.key().to_owned(),
            title: issue.get(Field::Title).cloned().unwrap_or(Value::Null),
            problem,
        })
        .collect();
    let lines: Vec<String> = findings
        .iter()
        .map(|finding| format!("{}: {}", finding.id, finding.problem))
        .collect();
    Ok(Reply::counted_rows("findings", findings, lines, "Clean").answered_from(st))
}
