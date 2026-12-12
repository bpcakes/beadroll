use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_store::view_selecting;

use super::super::{Context, Failure, Outcome, need_tracker};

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

struct LintResult {
    findings: Vec<LintFinding>,
}

impl From<LintResult> for Value {
    fn from(result: LintResult) -> Value {
        let count = result.findings.len() as i64;
        Fields::new()
            .with("findings", result.findings)
            .with("count", count)
            .into_value()
    }
}

pub(crate) fn lint(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let (st, candidate_uids) = view_selecting(ctx.ws, |st| {
        need_tracker(st)?;
        let uids: Vec<EventId> = st
            .issues()
            .filter(|issue| st.needs_acceptance_criteria(issue))
            .map(Issue::uid)
            .collect();
        Ok::<_, Failure>((uids.clone(), uids))
    })?;
    let mut missing = Vec::new();
    for uid in candidate_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let issue = issue.hydrated()?;
        if !issue
            .get(Field::AcceptanceCriteria)
            .is_some_and(Value::truthy)
        {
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
    let mut lines: Vec<String> = findings
        .iter()
        .map(|finding| format!("{}: {}", finding.id, finding.problem))
        .collect();
    if lines.is_empty() {
        lines.push("Clean".to_owned());
    }
    Ok(Outcome::new(LintResult { findings }, lines).answered_from(st))
}
