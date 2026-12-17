use beadroll_core::event::status;
use beadroll_core::json::{Fields, Value};
use beadroll_core::label::{labels_for_dimensions, multi_value_dimensions_scoped};

use super::super::select::{acceptance_candidates, lacks_acceptance};
use super::super::{Context, Failure, Reply};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FindingKind {
    MissingAcceptance,
    MultiValueDimension,
    ClosedDimension,
}

impl FindingKind {
    const fn as_str(self) -> &'static str {
        match self {
            FindingKind::MissingAcceptance => "missing_acceptance_criteria",
            FindingKind::MultiValueDimension => "multi_value_dimension",
            FindingKind::ClosedDimension => "closed_dimension",
        }
    }
}

struct LintFinding {
    id: String,
    title: Value,
    kind: FindingKind,
    problem: String,
    dimension: Option<String>,
    labels: Vec<String>,
}

impl From<LintFinding> for Value {
    fn from(finding: LintFinding) -> Value {
        Fields::new()
            .with("id", finding.id)
            .with("title", finding.title)
            .with("kind", finding.kind.as_str())
            .with("problem", finding.problem)
            .with_some("dimension", finding.dimension)
            .with_non_empty("labels", finding.labels)
            .into_value()
    }
}

pub(crate) fn lint(ctx: &Context<'_>) -> Result<Reply, Failure> {
    let exclusive_dims = ctx.ws.config.exclusive_dimensions();
    let closed_dims = ctx.ws.config.lint_closed_dimensions();
    let (st, candidate_uids) = ctx.select_issues(|st| Ok(acceptance_candidates(st, None)))?;
    let mut findings = Vec::new();
    for uid in candidate_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        if lacks_acceptance(hydrated) {
            findings.push(LintFinding {
                id: issue.key().to_owned(),
                title: st.brief_field(issue, "title").unwrap_or(Value::Null),
                kind: FindingKind::MissingAcceptance,
                problem: "missing acceptance criteria".to_owned(),
                dimension: None,
                labels: Vec::new(),
            });
        }
    }
    for issue in st.issues() {
        if !st.is_done(issue) {
            for (dimension, labels) in multi_value_dimensions_scoped(
                issue.labels().iter().map(String::as_str),
                exclusive_dims.as_deref(),
            ) {
                let problem = format!(
                    "multiple values for dimension '{dimension}': {}",
                    labels.join(", ")
                );
                findings.push(LintFinding {
                    id: issue.key().to_owned(),
                    title: st.brief_field(issue, "title").unwrap_or(Value::Null),
                    kind: FindingKind::MultiValueDimension,
                    problem,
                    dimension: Some(dimension),
                    labels,
                });
            }
        } else if !closed_dims.is_empty() && issue.status() == status::CLOSED {
            for (dimension, labels) in
                labels_for_dimensions(issue.labels().iter().map(String::as_str), &closed_dims)
            {
                let noun = if labels.len() == 1 { "label" } else { "labels" };
                let problem = format!(
                    "closed issue still has dimension '{dimension}' {noun}: {}",
                    labels.join(", ")
                );
                findings.push(LintFinding {
                    id: issue.key().to_owned(),
                    title: st.brief_field(issue, "title").unwrap_or(Value::Null),
                    kind: FindingKind::ClosedDimension,
                    problem,
                    dimension: Some(dimension),
                    labels,
                });
            }
        }
    }
    findings.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.problem.cmp(&b.problem))
    });
    let lines: Vec<String> = findings
        .iter()
        .map(|finding| format!("{}: {}", finding.id, finding.problem))
        .collect();
    Ok(Reply::counted_rows("findings", findings, lines, "Clean").answered_from(st))
}
