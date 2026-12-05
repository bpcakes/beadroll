use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::import::dry_run::{Preview, preview, problems};
use beadroll_core::import::{Step, plan_import, read_records};
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::state::State;
use beadroll_core::text::printed_text;
use beadroll_store::{Elsewhere, Workspace, elsewhere};

use super::super::{Failure, Line, Outcome, Tone, counted};

const BEADS_FILE: &str = ".beads/issues.jsonl";

const SHOWN: usize = 20;

struct ElsewhereRef {
    name: String,
    commits: u64,
}

impl From<ElsewhereRef> for Value {
    fn from(entry: ElsewhereRef) -> Value {
        Fields::new()
            .with("ref", entry.name)
            .with("commits", entry.commits as i64)
            .into_value()
    }
}

struct ElsewhereResult {
    refs: Vec<ElsewhereRef>,
    worktrees: Vec<String>,
}

impl From<ElsewhereResult> for Value {
    fn from(result: ElsewhereResult) -> Value {
        Fields::new()
            .with("refs", result.refs)
            .with("worktrees", result.worktrees)
            .into_value()
    }
}

enum DryRunOutcome {
    Importable {
        records: usize,
        new: usize,
        known: usize,
        retracted: usize,
        statuses: BTreeMap<String, usize>,
        unowned: Vec<String>,
        waiting: Vec<String>,
    },
    Refused {
        problems: Vec<String>,
    },
}

struct DryRunResult {
    file: String,
    outcome: DryRunOutcome,
    elsewhere: ElsewhereResult,
    prefix_not_applied: Option<String>,
}

impl From<DryRunResult> for Value {
    fn from(result: DryRunResult) -> Value {
        let mut out = Fields::new()
            .with("dry_run", true)
            .with("file", result.file);
        match result.outcome {
            DryRunOutcome::Importable {
                records,
                new,
                known,
                retracted,
                statuses,
                unowned,
                waiting,
            } => {
                let statuses: Object = statuses
                    .into_iter()
                    .map(|(status, count)| (status, Value::from(count as i64)))
                    .collect();
                out.set("importable", true)
                    .set("records", records as i64)
                    .set("new", new as i64)
                    .set("known", known as i64)
                    .set("retracted", retracted as i64)
                    .set("statuses", statuses)
                    .set("unowned", unowned)
                    .set("waiting", waiting);
            }
            DryRunOutcome::Refused { problems } => {
                out.set("importable", false).set("problems", problems);
            }
        }
        out.set("elsewhere", result.elsewhere)
            .set_some("prefix_not_applied", result.prefix_not_applied);
        out.into_value()
    }
}

pub(crate) struct DryRunSource<'a> {
    pub(crate) path: &'a OsStr,
    pub(crate) content: &'a str,
    pub(crate) notes: Vec<String>,
    pub(crate) refused_first: Option<String>,
    pub(crate) prefix_not_applied: Option<String>,
}

pub(crate) fn answer_dry_run(
    ws: &Workspace,
    state: &State,
    source: DryRunSource<'_>,
) -> Result<Outcome, Failure> {
    let shown = printed_text(source.path.as_bytes());
    let mut lines = vec![Line::from("Dry run: nothing imported, no remote asked.")];
    let planned = read_records(source.content, &shown)
        .and_then(|records| Ok((preview(state, &records), plan_import(state, &records)?)));
    let outcome = match (planned, source.refused_first) {
        (Ok((would, plan)), None) => {
            let retracted = (plan.steps.iter())
                .filter(|step| matches!(step, Step::DepRemove { .. }))
                .count();
            importable_lines(&mut lines, &would, retracted, &shown);
            DryRunOutcome::Importable {
                records: would.records,
                new: would.records - would.known,
                known: would.known,
                retracted,
                statuses: would.statuses,
                unowned: would.unowned,
                waiting: would.waiting,
            }
        }
        (planned, first) => {
            let mut found: Vec<String> = (problems(state, source.content, &shown).iter())
                .map(ToString::to_string)
                .collect();
            if let (true, Err(refused)) = (found.is_empty(), &planned) {
                found.push(refused.to_string());
            }
            if let Some(first) = first {
                found.insert(0, first);
            }
            lines.push(Line::toned(
                Tone::Error,
                format!(
                    "Would refuse {shown}: {}, nothing would be imported",
                    counted(found.len(), "problem", "problems")
                ),
            ));
            for problem in found.iter().take(SHOWN) {
                lines.push(Line::toned(Tone::Error, format!("  {problem}")));
            }
            if found.len() > SHOWN {
                lines.push(Line::from(format!(
                    "  and {} more (--json lists all)",
                    found.len() - SHOWN
                )));
            }
            DryRunOutcome::Refused { problems: found }
        }
    };
    let changes = elsewhere(&ws.settings, BEADS_FILE)?;
    let elsewhere = report_elsewhere(&mut lines, changes);
    lines.extend(source.notes.into_iter().map(Line::from));
    let result = DryRunResult {
        file: shown,
        outcome,
        elsewhere,
        prefix_not_applied: source.prefix_not_applied,
    };
    Ok(Outcome::new(result, lines))
}

fn importable_lines(lines: &mut Vec<Line>, would: &Preview, retracted: usize, shown: &str) {
    let new = would.records - would.known;
    let mut said = format!(
        "Would import {} from {shown}",
        counted(new, "issue", "issues")
    );
    if would.known > 0 {
        said.push_str(&format!(
            " ({} already here, left as they are)",
            would.known
        ));
    }
    lines.push(Line::from(said));
    if !would.statuses.is_empty() {
        let counts: Vec<String> = (would.statuses.iter())
            .map(|(status, count)| format!("{status} {count}"))
            .collect();
        lines.push(Line::from(format!("  {}", counts.join(", "))));
    }
    if retracted > 0 {
        lines.push(Line::from(format!(
            "Would take back {} the issues already here no longer list",
            counted(retracted, "dependency", "dependencies")
        )));
    }
    if !would.unowned.is_empty() {
        lines.push(Line::toned(
            Tone::Warning,
            format!(
                "No owner for {} (a claim, in bead): claim or reopen each after the import: {}",
                counted(
                    would.unowned.len(),
                    "in_progress issue",
                    "in_progress issues"
                ),
                listed(&would.unowned)
            ),
        ));
    }
    if !would.waiting.is_empty() {
        lines.push(Line::from(format!(
            "Depended on but in neither the tracker nor the file, kept until such an issue \
             arrives: {}, {}",
            counted(would.waiting.len(), "key", "keys"),
            listed(&would.waiting)
        )));
    }
}

fn report_elsewhere(lines: &mut Vec<Line>, changes: Elsewhere) -> ElsewhereResult {
    if !changes.refs.is_empty() || !changes.worktrees.is_empty() {
        lines.push(Line::toned(
            Tone::Warning,
            format!(
                "{BEADS_FILE} has changes this checkout lacks: bring them here and export again \
                 first, or the import misses them (a later import adds issues, never newer copies \
                 of them)"
            ),
        ));
        for (name, commits) in &changes.refs {
            lines.push(Line::from(format!(
                "  {name}: {} touching it that HEAD has not",
                counted(*commits as usize, "commit", "commits")
            )));
        }
        for tree in &changes.worktrees {
            lines.push(Line::from(format!("  {tree}: changes to it not committed")));
        }
    }
    ElsewhereResult {
        refs: changes
            .refs
            .into_iter()
            .map(|(name, commits)| ElsewhereRef { name, commits })
            .collect(),
        worktrees: changes.worktrees,
    }
}

fn listed(keys: &[String]) -> String {
    let mut said = keys
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if keys.len() > SHOWN {
        said.push_str(&format!(" and {} more", keys.len() - SHOWN));
    }
    said
}
