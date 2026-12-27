use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};

use crate::event::{Data, Envelope, FORMAT};
use crate::id::EventId;
use crate::json::{self, Format, Object, Value};
use crate::op::{IntegerField, Op};
use crate::state::Target;
use crate::text::str_of;

use super::JournalOrder;
use super::content::{Digest, Digester};

#[derive(Clone, Debug, PartialEq)]
pub struct Event(Arc<Read>);

#[derive(Clone, Debug, PartialEq)]
struct Read {
    id: EventId,
    deps: Box<[EventId]>,
    replica: Arc<str>,
    actor: Option<Arc<Value>>,
    rest: Option<Box<Rest>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rest {
    pub(crate) op: Op,
    pub(crate) issue: Option<Target>,
    pub(crate) place: Option<Arc<Value>>,
    pub(crate) imported: bool,
    trouble: Option<Box<Trouble>>,
    digest: Digest,
    source: Arc<Source>,
    counter: u64,
}

impl Rest {
    pub(crate) fn follows_in_attempt(&self, first: &Self) -> bool {
        self.source.order == JournalOrder::Attempt
            && self.source == first.source
            && first.counter.checked_add(1) == Some(self.counter)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) replica: Arc<str>,
    pub(crate) origin: Arc<str>,
    pub(crate) order: JournalOrder,
}

#[derive(Clone, Debug, PartialEq)]
enum Trouble {
    Invalid(String),
    Flaw(String),
}

static TAKEN: LazyLock<Rest> = LazyLock::new(|| Rest {
    op: Op::Invalid,
    issue: None,
    place: None,
    imported: false,
    trouble: None,
    digest: [0; 2],
    source: Arc::new(Source {
        replica: Arc::from(""),
        origin: Arc::from(""),
        order: JournalOrder::Attempt,
    }),
    counter: 0,
});

pub(super) fn is_current_format(value: &Value) -> bool {
    IntegerField::read(value).is_some_and(|value| value == IntegerField::from(FORMAT))
}

impl Rest {
    pub(crate) fn flaw(&self) -> Option<&str> {
        match self.trouble.as_deref() {
            Some(Trouble::Flaw(flaw)) => Some(flaw),
            _ => None,
        }
    }
}

pub(super) struct Admitted {
    pub(super) order: JournalOrder,
    pub(super) id: EventId,
    deps: Vec<EventId>,
    op: String,
    pub(super) replica: String,
    data: Object,
    issue: Option<String>,
    actor: Option<Value>,
    place: Option<Value>,
    trouble: Option<PendingTrouble>,
}

pub(super) struct PreparedRecord {
    order: JournalOrder,
    id: EventId,
    deps: Box<[EventId]>,
    op: Op,
    imported: bool,
    replica: String,
    issue: Option<Target>,
    actor: Option<Value>,
    place: Option<Value>,
    trouble: Option<Box<Trouble>>,
}

impl Admitted {
    pub(super) fn is_invalid(&self) -> bool {
        matches!(
            self.trouble,
            Some(PendingTrouble::Known(Trouble::Invalid(_)))
        )
    }

    pub(super) fn into_prepared(self) -> PreparedRecord {
        let Self {
            order,
            id,
            deps,
            op,
            replica,
            data,
            issue,
            actor,
            place,
            trouble,
        } = self;
        let imported = data.get("imported").is_some_and(Value::truthy);
        PreparedRecord {
            order,
            id,
            deps: deps.into_boxed_slice(),
            op: Op::read(&op, data),
            imported,
            replica,
            issue: issue.map(Target::from_string),
            actor,
            place,
            trouble: trouble.map(|problem| Box::new(problem.report())),
        }
    }
}

impl Admitted {
    fn new(
        envelope: Envelope,
        order: JournalOrder,
        id: EventId,
        trouble: Option<PendingTrouble>,
    ) -> Self {
        Self {
            order,
            id,
            trouble,
            deps: envelope.deps,
            op: envelope.op.unwrap_or_default(),
            replica: envelope.replica.unwrap_or_default(),
            data: match envelope.data {
                Data::Object(data) => data,
                _ => Object::new(),
            },
            issue: envelope.issue.into_string(),
            actor: envelope.actor,
            place: envelope.place,
        }
    }

    pub(super) fn for_replay(mut envelope: Envelope, order: JournalOrder) -> Result<Self, String> {
        let problem = envelope.problem();
        let Some(id) = envelope.id else {
            return Err(problem.unwrap_or_else(|| "id is not a UUID".into()));
        };
        let trouble = match problem {
            Some(problem) => Some(PendingTrouble::Known(Trouble::Invalid(problem))),
            None => future_format(&mut envelope).or_else(|| {
                envelope
                    .payload_problem()
                    .map(Trouble::Flaw)
                    .map(PendingTrouble::Known)
            }),
        };
        Ok(Self::new(envelope, order, id, trouble))
    }

    pub(super) fn for_batch(mut envelope: Envelope, order: JournalOrder) -> Result<Self, String> {
        match order {
            JournalOrder::Sequenced => Self::for_replay(envelope, order),
            JournalOrder::Attempt => {
                let id = envelope.attempt_id()?;
                let trouble = future_format(&mut envelope);
                Ok(Self::new(envelope, order, id, trouble))
            }
        }
    }
}

enum PendingTrouble {
    Known(Trouble),
    FutureFormat(Value),
}

impl PendingTrouble {
    fn report(self) -> Trouble {
        match self {
            Self::Known(problem) => problem,
            Self::FutureFormat(version) => Trouble::Flaw(format!(
                "event format v{} is not one this version of bead reads",
                str_of(&version)
            )),
        }
    }
}

fn future_format(envelope: &mut Envelope) -> Option<PendingTrouble> {
    envelope
        .v
        .take()
        .filter(|v| !is_current_format(v))
        .map(PendingTrouble::FutureFormat)
}

impl Event {
    pub(super) fn from_prepared(
        prepared: PreparedRecord,
        digest: Digest,
        source_replica: &str,
        origin: &str,
        counter: u64,
        shared: &mut Shared,
    ) -> Event {
        let PreparedRecord {
            order,
            id,
            deps,
            op,
            imported,
            replica,
            issue,
            actor,
            place,
            trouble,
        } = prepared;
        let source = shared.source(source_replica, origin, order);
        let replica = if *source.replica == replica {
            Arc::clone(&source.replica)
        } else {
            shared.text(&replica)
        };
        let rest = Rest {
            imported,
            op,
            issue,
            place: place.as_ref().map(|place| shared.value(place)),
            trouble,
            digest,
            source,
            counter,
        };
        Event(Arc::new(Read {
            id,
            deps,
            replica,
            actor: actor.as_ref().map(|actor| shared.value(actor)),
            rest: Some(Box::new(rest)),
        }))
    }

    pub(crate) fn applied(
        id: EventId,
        deps: Box<[EventId]>,
        replica: Arc<str>,
        actor: Option<Arc<Value>>,
    ) -> Event {
        Event(Arc::new(Read {
            id,
            deps,
            replica,
            actor,
            rest: None,
        }))
    }

    pub(crate) fn stand_in(
        placement: &Event,
        op: Op,
        deps: Box<[EventId]>,
        issue: Option<Target>,
    ) -> Event {
        let found = placement.rest();
        let source = Arc::clone(&found.source);
        let rest = Rest {
            op,
            issue,
            place: None,
            imported: false,
            trouble: None,
            digest: [0; 2],
            source: Arc::clone(&source),
            counter: found.counter,
        };
        Event(Arc::new(Read {
            id: placement.0.id,
            deps,
            replica: Arc::clone(&source.replica),
            actor: None,
            rest: Some(Box::new(rest)),
        }))
    }

    pub(crate) fn rest(&self) -> &Rest {
        self.0.rest.as_deref().unwrap_or(&TAKEN)
    }

    pub(crate) fn take_rest(&mut self) -> Box<Rest> {
        Arc::make_mut(&mut self.0)
            .rest
            .take()
            .unwrap_or_else(|| Box::new(TAKEN.clone()))
    }

    pub fn id(&self) -> EventId {
        self.0.id
    }

    pub fn deps(&self) -> &[EventId] {
        &self.0.deps
    }

    pub fn op(&self) -> &Op {
        &self.rest().op
    }

    pub fn op_name(&self) -> &str {
        self.op().name()
    }

    pub fn replica(&self) -> &str {
        &self.0.replica
    }

    pub fn issue(&self) -> Option<&Target> {
        self.rest().issue.as_ref()
    }

    pub fn actor(&self) -> Option<&Value> {
        self.0.actor.as_deref()
    }

    pub(crate) fn shared_replica(&self) -> &Arc<str> {
        &self.0.replica
    }

    pub(crate) fn shared_actor(&self) -> Option<&Arc<Value>> {
        self.0.actor.as_ref()
    }

    pub fn place(&self) -> Option<&Value> {
        self.rest().place.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn imported(&self) -> bool {
        self.rest().imported
    }

    pub fn origin(&self) -> &str {
        &self.rest().source.origin
    }

    /// The replica in whose journal this record was found, whichever one it names itself.
    pub fn found_in(&self) -> &str {
        &self.rest().source.replica
    }

    /// Why replay can place this record but cannot apply it.
    pub fn flaw(&self) -> Option<&str> {
        self.rest().flaw()
    }

    pub(crate) fn problem(&self) -> Option<&str> {
        match self.rest().trouble.as_deref() {
            Some(Trouble::Invalid(problem)) => Some(problem),
            _ => None,
        }
    }

    pub fn content_digest(&self) -> [u64; 2] {
        *self.digest()
    }

    pub(crate) fn digest(&self) -> &Digest {
        &self.rest().digest
    }

    pub(crate) fn source(&self) -> &Arc<Source> {
        &self.rest().source
    }

    pub(crate) fn counter(&self) -> u64 {
        self.rest().counter
    }

    pub(crate) fn own(&self) -> bool {
        self.problem().is_none() && self.0.replica == self.rest().source.replica
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Shared {
    texts: HashSet<Arc<str>>,
    values: HashMap<String, Arc<Value>>,
    recent: VecDeque<Arc<Value>>,
    last_source: Option<Arc<Source>>,
    pub(super) digester: Digester,
}

const RECENT: usize = 4;

impl Shared {
    fn source(&mut self, replica: &str, origin: &str, order: JournalOrder) -> Arc<Source> {
        if let Some(last) = &self.last_source
            && *last.replica == *replica
            && *last.origin == *origin
            && last.order == order
        {
            return Arc::clone(last);
        }
        let source = Arc::new(Source {
            replica: self.text(replica),
            origin: self.text(origin),
            order,
        });
        self.last_source = Some(Arc::clone(&source));
        source
    }

    pub(crate) fn text(&mut self, text: &str) -> Arc<str> {
        if let Some(held) = self.texts.get(text) {
            return Arc::clone(held);
        }
        let held: Arc<str> = Arc::from(text);
        self.texts.insert(Arc::clone(&held));
        held
    }

    pub(crate) fn value(&mut self, value: &Value) -> Arc<Value> {
        if let Some(held) = self.recent.iter().find(|held| json::identical(held, value)) {
            return Arc::clone(held);
        }
        let held = match json::write(value, Format::COMPACT) {
            Ok(written) => Arc::clone(
                self.values
                    .entry(written)
                    .or_insert_with(|| Arc::new(value.clone())),
            ),
            Err(_) => Arc::new(value.clone()),
        };
        if self.recent.len() == RECENT {
            self.recent.pop_back();
        }
        self.recent.push_front(Arc::clone(&held));
        held
    }
}
