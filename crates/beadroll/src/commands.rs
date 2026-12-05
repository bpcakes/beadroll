mod args;
mod claims;
mod comments;
mod context;
mod create;
mod delivered;
mod dep;
mod export;
mod failure;
#[cfg(test)]
mod held;
mod history;
mod import;
mod info;
mod init;
mod line;
mod list;
mod next;
mod ownership;
mod publish;
mod queries;
mod recap;
mod select;
mod show;
mod snapshot;
mod statuses;
mod sync;
mod transition;
mod update;

use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::state::{Issue, State, Target};
use beadroll_core::text::{repr_str, strip};
use beadroll_store::{
    Label, Workspace, normalize_path, pending_listed, read_texts, view, view_outline,
};
use beadroll_sync::{Emitter, Spent, unpublished_count};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchScope {
    Open,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportMode {
    Apply,
    DryRun,
}

pub(crate) use args::{
    ContentArgs, Payload, TextValidity, arg_text, arg_texts, encodable, field_args, resolve_arg,
    rpartition, split_args,
};
pub(crate) use claims::claims;
pub(crate) use comments::{CommentArgs, comments};
pub(crate) use context::{Context, OutputMode};
pub(crate) use create::{CreateArgs, create};
pub(crate) use delivered::Delivered;
pub(crate) use dep::dep;
pub(crate) use export::export;
pub(crate) use failure::Failure;
pub(crate) use history::{log, machines};
pub(crate) use import::import;
pub(crate) use info::info;
pub(crate) use init::{InitArgs, init};
pub(crate) use line::{Line, Tone, counted, say_not_shown, written};
pub(crate) use list::{FilterArgs, ListArgs, ReadyArgs, list, ready};
pub(crate) use next::claim_next;
pub(crate) use ownership::{OwnershipArgs, claim, release, takeover};
pub(crate) use queries::{blocked, lint, search};
pub(crate) use recap::{Layout, RecapArgs, recap};
pub(crate) use select::{Filters, first, listed, row, select};
pub(crate) use show::show;
pub(crate) use snapshot::snapshot;
pub(crate) use statuses::StatusOf;
pub(crate) use sync::{Expected, sync};
pub(crate) use transition::{Transition, TransitionArgs, transition};
pub(crate) use update::{UpdateArgs, update};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) result: Option<Value>,
    pub(crate) lines: Option<Vec<Line>>,
    pub(crate) raw: Option<String>,
    pub(crate) settled: bool,
    pub(crate) count_warning: Option<Failure>,
    pub(crate) held: Option<Box<dyn Held>>,
    pub(crate) notes: Notes,
    pub(crate) delivered: Option<Delivered>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Notes {
    #[default]
    WithAnswer,
    OnStderr,
}

pub(crate) trait Held: std::fmt::Debug {}

impl Held for State {}

impl Held for Spent {}

impl Outcome {
    pub(crate) fn new<L: Into<Line>>(result: impl Into<Value>, lines: Vec<L>) -> Outcome {
        Outcome {
            result: Some(result.into()),
            lines: Some(lines.into_iter().map(Into::into).collect()),
            raw: None,
            settled: false,
            count_warning: None,
            held: None,
            notes: Notes::WithAnswer,
            delivered: None,
        }
    }

    pub(crate) fn once_delivered(self, delivered: Option<Delivered>) -> Outcome {
        Outcome { delivered, ..self }
    }

    pub(crate) fn first_line_alone(self) -> Outcome {
        Outcome {
            notes: Notes::OnStderr,
            ..self
        }
    }

    pub(crate) fn raw(text: String) -> Outcome {
        Outcome {
            result: None,
            lines: None,
            raw: Some(text),
            settled: false,
            count_warning: None,
            held: None,
            notes: Notes::WithAnswer,
            delivered: None,
        }
    }

    pub(crate) fn published_itself(mut self, ws: &Workspace) -> Result<Outcome, Failure> {
        self.count_warning = note_unpublished(ws, &mut self.result, &mut self.lines)?;
        self.settled = true;
        Ok(self)
    }

    pub(crate) fn with_unpublished(mut self, counted: Option<Int>) -> Outcome {
        apply_unpublished(counted, &mut self.result, &mut self.lines);
        self.settled = true;
        self
    }

    pub(crate) fn after_its_publish(
        self,
        ws: &Workspace,
        warning: Option<&str>,
    ) -> Result<Outcome, Failure> {
        match warning {
            Some(_) => self.published_itself(ws),
            None => Ok(self),
        }
    }

    pub(crate) fn answered_from(self, state: State) -> Outcome {
        Outcome {
            held: Some(Box::new(state)),
            ..self
        }
    }

    pub(crate) fn wrote_in(self, spent: Spent) -> Outcome {
        Outcome {
            held: Some(Box::new(spent)),
            ..self
        }
    }
}

pub(crate) fn note_unpublished(
    ws: &Workspace,
    result: &mut Option<Value>,
    lines: &mut Option<Vec<Line>>,
) -> Result<Option<Failure>, Failure> {
    let counted = match unpublished_count(ws) {
        Ok(counted) => counted,
        Err(error) => {
            let failure = Failure::from(error);
            if !ws.committed() {
                return Err(failure);
            }
            let mut raw = b"write recorded locally; unpublished count unavailable: ".to_vec();
            raw.extend_from_slice(failure.raw.as_deref().unwrap_or(failure.message.as_bytes()));
            return Ok(Some(Failure::bytes(failure.code, raw)));
        }
    };
    apply_unpublished(counted, result, lines);
    Ok(None)
}

fn apply_unpublished(
    counted: Option<Int>,
    result: &mut Option<Value>,
    lines: &mut Option<Vec<Line>>,
) {
    let Some(behind) = counted.filter(|n| *n != Int::from(0)) else {
        return;
    };
    if let Some(Value::Object(result)) = result {
        result.insert("unpublished".into(), Value::Int(behind.clone()));
    }
    if let Some(lines) = lines {
        let plural = if behind == Int::from(1) { "" } else { "s" };
        lines.push(Line::toned(
            Tone::Warning,
            format!("{behind} event{plural} not yet published: bead sync"),
        ));
    }
}

pub(crate) fn text(value: &OsStr) -> Result<String, Failure> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::new(Code::Validation, "text is not valid UTF-8"))
}

pub(crate) fn view_of(ws: &Workspace, keys: &[impl AsRef<OsStr>]) -> Result<State, Failure> {
    texts_of(ws, view_outline(ws)?, keys)
}

pub(crate) fn view_of_written(
    ws: &Workspace,
    st: State,
    keys: &[impl AsRef<OsStr>],
) -> Result<State, Failure> {
    texts_of(ws, pending_listed(ws, st)?, keys)
}

fn texts_of(ws: &Workspace, st: State, keys: &[impl AsRef<OsStr>]) -> Result<State, Failure> {
    let uids: Vec<_> = (keys.iter())
        .filter_map(|key| resolve_arg(&st, key.as_ref()).ok().map(Issue::uid))
        .collect();
    texts_in(ws, st, uids)
}

pub(crate) fn texts_in(
    ws: &Workspace,
    mut st: State,
    uids: impl IntoIterator<Item = EventId>,
) -> Result<State, Failure> {
    if read_texts(ws, &mut st, uids) {
        return Ok(st);
    }
    Ok(view(ws)?)
}

pub(crate) fn tracker_name(meta: &beadroll_core::metadata::Metadata, st: &State) -> Option<Value> {
    (meta.value("name").filter(|name| name.truthy()))
        .or_else(|| st.name().filter(|name| name.truthy()))
        .cloned()
}

pub(crate) fn holds_nothing(text: impl AsRef<OsStr>) -> bool {
    beadroll_core::text::strip(&text.as_ref().to_string_lossy()).is_empty()
}

pub(crate) fn need_tracker(st: &State) -> Result<(), Failure> {
    if st.prefix().is_none() {
        return Err(Failure::new(
            Code::NotInitialized,
            "no tracker for this repository here yet: run `bead sync` to fetch it from its remote, or \
             `bead init` to start one if it has none",
        ));
    }
    Ok(())
}

pub(crate) fn resolve<'s>(st: &'s State, key: &str) -> Result<&'s Issue, Failure> {
    st.resolve(key)
        .ok_or_else(|| issue_not_found(key.as_bytes()))
}

pub(crate) fn issue_not_found(key: &[u8]) -> Failure {
    let mut message = b"Issue not found: ".to_vec();
    message.extend_from_slice(key);
    Failure::bytes(Code::IssueNotFound, message)
}

pub(crate) fn parse_priority(value: &str) -> Result<i64, Failure> {
    let digits = value.strip_prefix(['P', 'p']).unwrap_or(value);
    match digits.as_bytes() {
        [d @ b'0'..=b'4'] => Ok(i64::from(d - b'0')),
        _ => Err(priority_out_of_range(&repr_str(value))),
    }
}

pub(crate) fn priority_out_of_range(shown: &str) -> Failure {
    Failure::new(
        Code::Validation,
        format!("priority must be 0-4, got {shown}"),
    )
}

pub(crate) fn split_list(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(strip)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn read_utf8(path: &OsStr, what: &OsStr) -> Result<String, Failure> {
    if path == "-" && crate::sys::stdin_closed() {
        return Err(Failure::new(
            Code::Io,
            "standard input is closed, so - cannot be read",
        ));
    }
    let raw = if path == "-" {
        let mut raw = Vec::new();
        std::io::stdin()
            .read_to_end(&mut raw)
            .map_err(|e| Failure::from(beadroll_git::IoError::bare(&e)))?;
        raw
    } else {
        let path = normalize_path(path);
        std::fs::read(&path).map_err(|e| Failure::from(beadroll_git::IoError::at(&e, &path)))?
    };
    String::from_utf8(raw).map_err(|_| {
        Failure::bytes(
            Code::Validation,
            [what.as_bytes(), b" is not valid UTF-8"].concat(),
        )
    })
}

pub(crate) fn refuse_foreign_claim(issue: &Issue, me: &Label) -> Result<(), Failure> {
    match issue.claim() {
        Some(held) if !me.is(&held.owner) => Err(Failure::new(
            Code::ClaimedByOther,
            format!(
                "{} is claimed by {}: use `bead takeover` first, or --force",
                issue.key(),
                held.owner
            ),
        )),
        _ => Ok(()),
    }
}

pub(crate) fn ended_by(issue: &Issue, me: &Label) -> bool {
    (issue.last_ended())
        .is_some_and(|last| me.is(&last.by) && matches!(last.how, "close" | "delete"))
}

pub(crate) fn issue_line(verb: &str, item: &Object) -> String {
    let field = |name: &str| {
        (item.get(name))
            .map(beadroll_core::text::str_of)
            .unwrap_or_default()
    };
    format!("{verb} {}: {}", field("id"), field("title"))
}

pub(crate) fn edge_data(to: &str, kind: &str) -> Object {
    let mut data = Object::new();
    data.insert("to".into(), Value::from(to));
    data.insert("type".into(), Value::from(kind));
    data
}

pub(crate) fn remove_edge(
    tx: &mut Emitter<'_>,
    st: &State,
    issue: &Issue,
    to: &Target,
    kind: Option<&str>,
) -> Result<(), Failure> {
    let uid = issue.uid();
    let imported = issue.dep_tags().iter().any(|(edge, tags)| {
        edge.to() == to && kind.is_none_or(|kind| kind == edge.kind()) && tags.contains_key(&uid)
    });
    let kind = kind.map_or(Value::Null, Value::from);
    let mut data = Object::new();
    data.insert("to".into(), Value::from(to.to_string()));
    data.insert("type".into(), kind.clone());
    tx.emit(OpName::DepRemove, Some(&uid.to_string()), data, None)?;
    if imported {
        let mut data = Object::new();
        data.insert("key".into(), Value::from(&*st.target_key(to)));
        data.insert("type".into(), kind);
        tx.emit(OpName::DepRemove, Some(&uid.to_string()), data, None)?;
    }
    Ok(())
}
