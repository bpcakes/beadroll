use beadroll_core::json::{self, Fields, Format, Int, Object, SpacedRows, Value};
use beadroll_core::state::State;
use beadroll_git::Env;
use beadroll_store::Workspace;
use beadroll_sync::{Accepted, Spent, unpublished_count};

use super::{Delivered, Failure, Line, ProjectTarget, Tone, project_value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamWrite {
    Written,
    Closed,
}

pub(crate) trait StreamSink {
    fn write_event(&mut self, event: Value) -> Result<StreamWrite, Failure>;
    fn warn(&mut self, warning: &Failure);
}

type StreamRunner = Box<dyn FnOnce(&mut dyn StreamSink) -> Result<(), Failure>>;

pub(crate) struct Streamed {
    git_env: Env,
    run: StreamRunner,
}

impl std::fmt::Debug for Streamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Streamed")
    }
}

impl Streamed {
    pub(crate) fn new(
        git_env: Env,
        run: impl FnOnce(&mut dyn StreamSink) -> Result<(), Failure> + 'static,
    ) -> Self {
        Self {
            git_env,
            run: Box::new(run),
        }
    }

    pub(crate) fn git_env(&self) -> &Env {
        &self.git_env
    }

    pub(crate) fn run(self, sink: &mut dyn StreamSink) -> Result<(), Failure> {
        (self.run)(sink)
    }
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Structured(Reply),
    Raw { text: String, state: Box<State> },
    Stream(Streamed),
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
pub(crate) enum JsonReply {
    Data {
        value: Value,
        projection: Option<(Vec<String>, ProjectTarget)>,
    },
    Rows(SpacedRows),
}

impl JsonReply {
    pub(crate) fn encode(self) -> Result<String, json::WriteError> {
        match self {
            Self::Data { value, projection } => {
                let value = match projection {
                    Some((fields, target)) => project_value(value, &fields, target),
                    None => value,
                };
                json::write(&value, Format::SPACED)
            }
            Self::Rows(rows) => rows.finish(),
        }
    }

    fn object_mut(&mut self) -> Option<&mut Object> {
        match self {
            Self::Data {
                value: Value::Object(object),
                ..
            } => Some(object),
            Self::Data { .. } => None,
            Self::Rows(rows) => rows.fields_mut(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) json: JsonReply,
    pub(crate) lines: Vec<Line>,
    pub(crate) publication: Publication,
    pub(crate) held: Option<Box<dyn Held>>,
    pub(crate) notes: Notes,
    pub(crate) delivered: Option<Delivered>,
    pub(crate) active_workspace: Option<Box<Workspace>>,
    pub(crate) json_warning: Option<Box<Value>>,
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
        let json = JsonReply::Data {
            value: result.into(),
            projection: None,
        };
        Self::from_json(json, lines.into_iter().map(Into::into).collect())
    }

    pub(super) fn rows(rows: SpacedRows) -> Reply {
        Self::from_json(JsonReply::Rows(rows), Vec::new())
    }

    fn from_json(json: JsonReply, lines: Vec<Line>) -> Reply {
        Reply {
            json,
            lines,
            publication: Publication::Pending,
            held: None,
            notes: Notes::WithAnswer,
            delivered: None,
            active_workspace: None,
            json_warning: None,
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

    pub(crate) fn with_json_warning(self, json_warning: Option<Value>) -> Reply {
        Reply {
            json_warning: json_warning.map(Box::new),
            ..self
        }
    }

    pub(super) fn projected_from(self, state: State, fields: Option<Vec<String>>) -> Self {
        self.projected(fields, ProjectTarget::Root)
            .answered_from(state)
    }

    pub(crate) fn projected(mut self, fields: Option<Vec<String>>, target: ProjectTarget) -> Reply {
        if let JsonReply::Data { projection, .. } = &mut self.json {
            *projection = fields.map(|fields| (fields, target));
        }
        self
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
        if let Some(result) = self.json.object_mut() {
            result.insert("unpublished".into(), Value::Int(behind.clone()));
        }
        let plural = if behind == Int::from(1) { "" } else { "s" };
        self.lines.push(Line::toned(
            Tone::Warning,
            format!("{behind} event{plural} not yet published: bead sync"),
        ));
    }
}
