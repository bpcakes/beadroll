mod dry_run;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_core::code::Code;
use beadroll_core::import::{Step, Target, plan_import, read_records};
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_store::{ViewError, Workspace, load_journal};
use beadroll_sync::{Tx, writing_spent};

pub(crate) use self::dry_run::{DryRunSource, answer_dry_run};
use super::{Context, Failure, Outcome, counted, need_tracker, read_utf8};
use crate::commands::ImportMode;

struct ImportResult {
    imported: usize,
    taken_back: Option<usize>,
}

impl From<ImportResult> for Value {
    fn from(result: ImportResult) -> Value {
        Fields::new()
            .with("imported", result.imported as i64)
            .with_some("taken_back", result.taken_back.map(|n| n as i64))
            .into_value()
    }
}

pub(crate) fn import(
    ctx: &Context<'_>,
    path: &OsStr,
    mode: ImportMode,
) -> Result<Outcome, Failure> {
    if mode == ImportMode::DryRun {
        let state = read_only(ctx.ws)?;
        need_tracker(&state)?;
        let content = read_utf8(path, path)?;
        let source = DryRunSource {
            path,
            content: &content,
            notes: Vec::new(),
            refused_first: None,
            prefix_not_applied: None,
        };
        let answer = answer_dry_run(ctx.ws, &state, source)?;
        return Ok(answer.answered_from(state));
    }
    let (imported, spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        need_tracker(tx.state()?)?;
        import_records(tx, path)
    })?;
    let line = imported_line(&imported);
    let result = ImportResult {
        imported: imported.issues,
        taken_back: (imported.taken_back > 0).then_some(imported.taken_back),
    };
    Ok(Outcome::new(result, vec![line]).wrote_in(spent))
}

pub(crate) struct Imported {
    pub(crate) issues: usize,
    pub(crate) taken_back: usize,
}

fn imported_line(imported: &Imported) -> String {
    let mut line = format!("Imported {} issues", imported.issues);
    if imported.taken_back > 0 {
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
                let mut payload = Fields::new().with("to", to);
                payload.extend(data);
                let issue = made(issue)?;
                tx.emit(OpName::DepAdd, Some(&issue), payload.into_object(), None)?;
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
