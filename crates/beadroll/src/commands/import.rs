use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_core::code::Code;
use beadroll_core::import::dry_run::{Preview, preview, problems};
use beadroll_core::import::{Step, Target, plan_import, read_records};
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_core::text::printed_text;
use beadroll_store::{Elsewhere, ViewError, Workspace, elsewhere, load_journal};
use beadroll_sync::{Tx, writing_spent};

use super::{Context, Failure, Line, Outcome, Tone, counted, need_tracker, read_utf8};
use crate::commands::ImportMode;

const BEADS_FILE: &str = ".beads/issues.jsonl";

const SHOWN: usize = 20;

pub(crate) fn import(
    ctx: &Context<'_>,
    path: &OsStr,
    mode: ImportMode,
) -> Result<Outcome, Failure> {
    if mode == ImportMode::DryRun {
        let state = read_only(ctx.ws)?;
        need_tracker(&state)?;
        let content = read_utf8(path, path)?;
        let answer = answer_dry_run(ctx.ws, &state, (path, &content), Vec::new(), None)?;
        return Ok(answer.answered_from(state));
    }
    let (imported, spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        need_tracker(tx.state()?)?;
        import_records(tx, path)
    })?;
    let mut result = Object::new();
    result.insert("imported".into(), Value::from(imported.issues as i64));
    let line = imported_line(&mut result, &imported);
    Ok(Outcome::new(result, vec![line]).wrote_in(spent))
}

pub(crate) struct Imported {
    pub(crate) issues: usize,
    pub(crate) taken_back: usize,
}

pub(crate) fn imported_line(result: &mut Object, imported: &Imported) -> String {
    let mut line = format!("Imported {} issues", imported.issues);
    if imported.taken_back > 0 {
        result.insert("taken_back".into(), Value::from(imported.taken_back as i64));
        line.push_str(&format!(
            ", took back {}",
            counted(imported.taken_back, "dependency", "dependencies")
        ));
    }
    line
}

pub(crate) fn tracker_prefix(
    path: &OsStr,
    records: &[Value],
    cwd: &Path,
) -> Result<Option<String>, Failure> {
    let file = cwd.join(path);
    let beads = file.parent().filter(|_| path != "-");
    if let Some(configured) = beads.map(configured_prefix).transpose()?.flatten() {
        let keyed = |record: &Value| {
            let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
            id.strip_prefix(configured.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        };
        if !records.iter().all(keyed) {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "the records to import are not all keyed under {configured}, the prefix \
                     config.yaml beside them names: give --prefix"
                ),
            ));
        }
        return Ok(Some(configured));
    }
    let Some(shared) = shared_prefix(records)? else {
        return Ok(None);
    };
    let named = (beads.filter(|dir| dir.file_name() == Some(OsStr::new(".beads"))))
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(OsStr::to_str);
    Ok(Some(match named {
        Some(name) if shared == name || shared.starts_with(&format!("{name}-")) => name.to_owned(),
        _ => shared,
    }))
}

fn configured_prefix(beads: &Path) -> Result<Option<String>, Failure> {
    let file = beads.join("config.yaml");
    let text = match std::fs::read(&file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(beadroll_git::IoError::at(&error, &file).into()),
    };
    let without_comment = |value: &str| {
        let at = (value.char_indices().skip(1))
            .find(|(at, c)| *c == '#' && value[..*at].ends_with(char::is_whitespace))
            .map_or(value.len(), |(at, _)| at);
        value[..at].to_owned()
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value = (text.lines())
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| matches!(key.trim_end(), "issue_prefix" | "issue-prefix"))
        .map(|(_, value)| without_comment(value))
        .map(|value| value.trim().trim_matches(['"', '\'']).to_owned())
        .find(|value| !value.is_empty());
    if let Some(value) = &value
        && value.starts_with(['|', '>', '!', '&', '*', '[', '{', '@', '`'])
    {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "the issue prefix {} names ({value}) is YAML bead does not read: give --prefix",
                file.display()
            ),
        ));
    }
    Ok(value)
}

pub(crate) fn export_records(content: &str, path: &OsStr) -> Result<Vec<Value>, Failure> {
    Ok(match path.to_str() {
        Some(shown) => read_records(content, shown)?,
        None => read_records(content, "").map_err(|error| {
            let message = [path.as_bytes(), error.to_string().as_bytes()].concat();
            Failure::bytes(error.code(), message)
        })?,
    })
}

pub(crate) fn shared_prefix(records: &[Value]) -> Result<Option<String>, Failure> {
    let stems: Vec<&str> = (records.iter())
        .filter_map(|record| record.get("id").and_then(Value::as_str))
        .filter_map(|id| id.rsplit_once('-').map(|(stem, _)| stem))
        .collect();
    let Some((first, rest)) = stems.split_first() else {
        return Ok(None);
    };
    let mut shared: Vec<&str> = first.split('-').collect();
    for stem in rest {
        let common = (shared.iter().zip(stem.split('-')))
            .take_while(|(a, b)| **a == *b)
            .count();
        shared.truncate(common);
    }
    let prefix = shared.join("-");
    if prefix.is_empty() {
        let mut named: Vec<&str> = stems
            .iter()
            .map(|stem| stem.split('-').next().unwrap_or(""))
            .collect();
        named.sort_unstable();
        named.dedup();
        let named: Vec<String> = named
            .iter()
            .map(|n| {
                if n.is_empty() {
                    "''".to_owned()
                } else {
                    (*n).to_owned()
                }
            })
            .collect();
        return Err(Failure::new(
            Code::Validation,
            format!(
                "the records to import share no prefix (they begin {}): give --prefix",
                named.join(", ")
            ),
        ));
    }
    Ok(Some(prefix))
}

pub(crate) fn import_records(tx: &mut Tx<'_>, path: &OsStr) -> Result<Imported, Failure> {
    let content = read_utf8(path, path)?;
    let records = export_records(&content, path)?;
    drop(content);
    import_read(tx, records)
}

pub(crate) fn import_read(tx: &mut Tx<'_>, records: Vec<Value>) -> Result<Imported, Failure> {
    let plan = plan_import(tx.state()?, &records)?;
    drop(records);
    let mut created: Vec<String> = Vec::new();
    let mut taken_back = 0;
    for step in plan.steps {
        match step {
            Step::DepRemove { issue, data } => {
                tx.emit(OpName::DepRemove, Some(&issue.to_string()), data, None)?;
                taken_back += 1;
            }
            Step::Create(data) => {
                created.push(tx.emit(OpName::Create, None, data, None)?.to_string());
            }
            Step::DepAdd { issue, to, data } => {
                let made = |n: usize| {
                    created.get(n).cloned().ok_or_else(|| {
                        Failure::new(
                            Code::Validation,
                            format!("the import's plan names create {n}, which it does not hold"),
                        )
                    })
                };
                let to = match to {
                    Target::Issue(uid) => uid.to_string(),
                    Target::Created(n) => made(n)?,
                };
                let mut payload = Object::new();
                payload.insert("to".into(), Value::from(to));
                payload.extend(data);
                let issue = made(issue)?;
                tx.emit(OpName::DepAdd, Some(&issue), payload, None)?;
            }
        }
    }
    Ok(Imported {
        issues: plan.imported,
        taken_back,
    })
}

pub(crate) fn read_only(ws: &Workspace) -> Result<State, Failure> {
    Ok(replay(load_journal(ws)?).map_err(ViewError::from)?)
}

pub(crate) fn answer_dry_run(
    ws: &Workspace,
    state: &State,
    (path, content): (&OsStr, &str),
    notes: Vec<String>,
    refused_first: Option<String>,
) -> Result<Outcome, Failure> {
    let shown = printed_text(path.as_bytes());
    let mut result = Object::new();
    result.insert("dry_run".into(), Value::Bool(true));
    result.insert("file".into(), Value::from(shown.as_str()));
    let mut lines = vec![Line::from("Dry run: nothing imported, no remote asked.")];
    let planned = read_records(content, &shown)
        .and_then(|records| Ok((preview(state, &records), plan_import(state, &records)?)));
    match (planned, refused_first) {
        (Ok((would, plan)), None) => {
            let retracted = (plan.steps.iter())
                .filter(|step| matches!(step, Step::DepRemove { .. }))
                .count();
            result.insert("importable".into(), Value::Bool(true));
            importable(&mut result, &mut lines, &would, retracted, &shown);
        }
        (planned, first) => {
            let mut found: Vec<String> = (problems(state, content, &shown).iter())
                .map(ToString::to_string)
                .collect();
            if let (true, Err(refused)) = (found.is_empty(), &planned) {
                found.push(refused.to_string());
            }
            if let Some(first) = first {
                found.insert(0, first);
            }
            result.insert("importable".into(), Value::Bool(false));
            let messages: Vec<Value> = found.iter().map(|p| Value::from(p.to_string())).collect();
            result.insert("problems".into(), Value::Array(messages));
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
        }
    }
    let changes = elsewhere(&ws.settings, BEADS_FILE)?;
    report_elsewhere(&mut result, &mut lines, &changes);
    lines.extend(notes.into_iter().map(Line::from));
    Ok(Outcome::new(result, lines))
}

fn importable(
    result: &mut Object,
    lines: &mut Vec<Line>,
    would: &Preview,
    retracted: usize,
    shown: &str,
) {
    let new = would.records - would.known;
    for (name, count) in [
        ("records", would.records),
        ("new", new),
        ("known", would.known),
    ] {
        result.insert(name.into(), Value::from(count as i64));
    }
    result.insert("retracted".into(), Value::from(retracted as i64));
    let statuses: Object = (would.statuses.iter())
        .map(|(status, count)| (status.clone(), Value::from(*count as i64)))
        .collect();
    result.insert("statuses".into(), Value::from(statuses));
    let keys =
        |keys: &[String]| Value::Array(keys.iter().map(|k| Value::from(k.as_str())).collect());
    result.insert("unowned".into(), keys(&would.unowned));
    result.insert("waiting".into(), keys(&would.waiting));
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

fn report_elsewhere(result: &mut Object, lines: &mut Vec<Line>, changes: &Elsewhere) {
    let refs: Vec<Value> = (changes.refs.iter())
        .map(|(name, commits)| {
            let mut entry = Object::new();
            entry.insert("ref".into(), Value::from(name.as_str()));
            entry.insert("commits".into(), Value::from(*commits as i64));
            Value::from(entry)
        })
        .collect();
    let worktrees: Vec<Value> = (changes.worktrees.iter())
        .map(|tree| Value::from(tree.as_str()))
        .collect();
    let mut found = Object::new();
    found.insert("refs".into(), Value::Array(refs));
    found.insert("worktrees".into(), Value::Array(worktrees));
    result.insert("elsewhere".into(), Value::from(found));
    if changes.refs.is_empty() && changes.worktrees.is_empty() {
        return;
    }
    lines.push(Line::toned(
        Tone::Warning,
        format!(
            "{BEADS_FILE} has changes this checkout lacks: bring them here and export again first, \
             or the import misses them (a later import adds issues, never newer copies of them)"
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
