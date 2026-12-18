use std::collections::BTreeMap;

use beadroll_core::event::status;
use beadroll_core::json::{Fields, Value};
use beadroll_core::label::{labels_for_dimensions, multi_value_dimensions_scoped};
use beadroll_core::state::Issue;
use beadroll_core::text::repr_str;

use super::super::select::{acceptance_candidates, external_ref, lacks_acceptance};
use super::super::{Context, Failure, Reply};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FindingKind {
    MissingAcceptance,
    MultiValueDimension,
    ClosedDimension,
    DuplicateExternalRef,
}

impl FindingKind {
    const fn as_str(self) -> &'static str {
        match self {
            FindingKind::MissingAcceptance => "missing_acceptance_criteria",
            FindingKind::MultiValueDimension => "multi_value_dimension",
            FindingKind::ClosedDimension => "closed_dimension",
            FindingKind::DuplicateExternalRef => "duplicate_external_ref",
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
    external_ref: Option<String>,
    duplicate_of: Option<String>,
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
            .with_some("external_ref", finding.external_ref)
            .with_some("duplicate_of", finding.duplicate_of)
            .into_value()
    }
}

pub(crate) fn lint(ctx: &Context<'_>) -> Result<Reply, Failure> {
    let exclusive_dims = ctx.ws.config.exclusive_dimensions();
    let closed_dims = ctx.ws.config.lint_closed_dimensions();
    let (st, candidate_uids) = ctx.select_issues(|st| Ok(acceptance_candidates(st, None)))?;
    let mut findings = Vec::new();
    let finding = |issue: &Issue, kind, problem| LintFinding {
        id: issue.key().to_owned(),
        title: st.brief_field(issue, "title").unwrap_or(Value::Null),
        kind,
        problem,
        dimension: None,
        labels: Vec::new(),
        external_ref: None,
        duplicate_of: None,
    };
    for uid in candidate_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        if lacks_acceptance(hydrated) {
            findings.push(finding(
                issue,
                FindingKind::MissingAcceptance,
                "missing acceptance criteria".to_owned(),
            ));
        }
    }
    let mut references: BTreeMap<&str, Vec<&Issue>> = BTreeMap::new();
    for issue in st.issues() {
        if !st.is_done(issue) {
            if let Some(key) = external_ref(issue)? {
                references.entry(key).or_default().push(issue);
            }
            for (dimension, labels) in multi_value_dimensions_scoped(
                issue.labels().iter().map(String::as_str),
                exclusive_dims.as_deref(),
            ) {
                let problem = format!(
                    "multiple values for dimension '{dimension}': {}",
                    labels.join(", ")
                );
                findings.push(LintFinding {
                    dimension: Some(dimension),
                    labels,
                    ..finding(issue, FindingKind::MultiValueDimension, problem)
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
                    dimension: Some(dimension),
                    labels,
                    ..finding(issue, FindingKind::ClosedDimension, problem)
                });
            }
        }
    }
    for (key, mut issues) in references {
        issues.sort_unstable_by_key(|issue| issue.key());
        if let [first, rest @ ..] = issues.as_slice() {
            for issue in rest {
                let problem = format!(
                    "duplicate external_ref {}, also used by {}",
                    repr_str(key),
                    first.key()
                );
                findings.push(LintFinding {
                    external_ref: Some(key.to_owned()),
                    duplicate_of: Some(first.key().to_owned()),
                    ..finding(issue, FindingKind::DuplicateExternalRef, problem)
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
