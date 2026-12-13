use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::State;
use beadroll_store::Workspace;
use beadroll_sync::{Accepted, Spent, unpublished_count};

use super::{Delivered, Failure, Line, ProjectTarget, Tone};

#[derive(Debug)]
pub(crate) enum Outcome {
    Structured(Reply),
    Raw { text: String, state: Box<State> },
}

impl From<Reply> for Outcome {
    fn from(reply: Reply) -> Self {
        Self::Structured(reply)
    }
}

#[derive(Debug)]
pub(crate) enum Publication {
    Pending,
    Settled(Option<Box<Failure>>),
}

#[derive(Debug)]
pub(crate) struct FieldProjection {
    pub(crate) fields: Vec<String>,
    pub(crate) target: ProjectTarget,
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) result: Value,
    pub(crate) lines: Vec<Line>,
    pub(crate) projection: Option<FieldProjection>,
    pub(crate) publication: Publication,
    pub(crate) held: Option<Box<dyn Held>>,
    pub(crate) notes: Notes,
    pub(crate) delivered: Option<Delivered>,
    pub(crate) active_workspace: Option<Box<Workspace>>,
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

impl Held for beadroll_core::snapshot::Snapshot {}

impl Reply {
    pub(crate) fn new<L: Into<Line>>(result: impl Into<Value>, lines: Vec<L>) -> Reply {
        Reply {
            result: result.into(),
            lines: lines.into_iter().map(Into::into).collect(),
            projection: None,
            publication: Publication::Pending,
            held: None,
            notes: Notes::WithAnswer,
            delivered: None,
            active_workspace: None,
        }
    }

    pub(super) fn counted_rows(
        name: &str,
        rows: Vec<impl Into<Value>>,
        lines: Vec<impl Into<Line>>,
        empty: &str,
    ) -> Reply {
        let count = rows.len() as i64;
        let result = Fields::new()
            .with(name, rows)
            .with("count", count)
            .into_value();
        let mut reply = Self::new(result, lines);
        if reply.lines.is_empty() {
            reply.lines.push(Line::from(empty));
        }
        reply
    }

    pub(crate) fn in_workspace(self, active_workspace: Option<Workspace>) -> Reply {
        Reply {
            active_workspace: active_workspace.map(Box::new),
            ..self
        }
    }

    pub(super) fn projected_from(self, state: State, fields: Option<Vec<String>>) -> Self {
        self.projected(fields, ProjectTarget::Root)
            .answered_from(state)
    }

    pub(crate) fn projected(self, fields: Option<Vec<String>>, target: ProjectTarget) -> Reply {
        let projection = fields.map(|fields| FieldProjection { fields, target });
        Reply { projection, ..self }
    }

    pub(super) fn retire_on_delivery(self, accepted: Option<Accepted>) -> Self {
        self.once_delivered(accepted.map(|accepted| Delivered::new(move || Ok(accepted.retire()?))))
    }

    pub(crate) fn once_delivered(self, delivered: Option<Delivered>) -> Reply {
        Reply { delivered, ..self }
    }

    pub(crate) fn first_line_alone(self) -> Reply {
        Reply {
            notes: Notes::OnStderr,
            ..self
        }
    }

    pub(crate) fn published_itself(mut self, ws: &Workspace) -> Result<Reply, Failure> {
        self.publication = Publication::Settled(self.note_unpublished(ws)?.map(Box::new));
        Ok(self)
    }

    pub(crate) fn with_unpublished(mut self, counted: Option<Int>) -> Reply {
        self.apply_unpublished(counted);
        self.settled()
    }

    pub(crate) fn after_its_publish(
        self,
        ws: &Workspace,
        warning: Option<&str>,
    ) -> Result<Reply, Failure> {
        match warning {
            Some(_) => self.published_itself(ws),
            None => Ok(self),
        }
    }

    pub(crate) fn settled(self) -> Reply {
        Reply {
            publication: Publication::Settled(None),
            ..self
        }
    }

    pub(crate) fn answered_from(self, state: State) -> Reply {
        Reply {
            held: Some(Box::new(state)),
            ..self
        }
    }

    pub(crate) fn answered_from_snapshot(
        self,
        snapshot: beadroll_core::snapshot::Snapshot,
    ) -> Reply {
        Reply {
            held: Some(Box::new(snapshot)),
            ..self
        }
    }

    pub(crate) fn wrote_in(self, spent: Spent) -> Reply {
        Reply {
            held: Some(Box::new(spent)),
            ..self
        }
    }

    pub(crate) fn note_unpublished(&mut self, ws: &Workspace) -> Result<Option<Failure>, Failure> {
        match unpublished_count(ws) {
            Ok(counted) => {
                self.apply_unpublished(counted);
                Ok(None)
            }
            Err(error) if !ws.committed() => Err(error.into()),
            Err(error) => {
                let failure = Failure::from(error);
                let mut raw = b"write recorded locally; unpublished count unavailable: ".to_vec();
                raw.extend_from_slice(failure.raw.as_deref().unwrap_or(failure.message.as_bytes()));
                Ok(Some(Failure::bytes(failure.code, raw)))
            }
        }
    }

    fn apply_unpublished(&mut self, counted: Option<Int>) {
        let Some(behind) = counted.filter(|n| *n != Int::from(0)) else {
            return;
        };
        if let Value::Object(result) = &mut self.result {
            result.insert("unpublished".into(), Value::Int(behind.clone()));
        }
        let plural = if behind == Int::from(1) { "" } else { "s" };
        self.lines.push(Line::toned(
            Tone::Warning,
            format!("{behind} event{plural} not yet published: bead sync"),
        ));
    }
}
