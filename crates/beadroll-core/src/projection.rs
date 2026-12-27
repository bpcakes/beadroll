mod appended;
pub(crate) mod codec;
mod extend;
mod extension;
mod parts;
mod state_codec;
mod text_codec;
mod writeback;

use std::collections::{BTreeSet, HashMap, HashSet};

pub use self::parts::decode_state_with;
pub use self::state_codec::{IssueGroup, IssueKeys};
use crate::id::EventId;
use crate::journal::Journal;
use crate::order::position;
use crate::replay::replayed;
pub use crate::state::{ContentSum, TextsGeneration};
use crate::state::{KeySpace, State, TextPlace, Texts};

use text_codec::read_texts;

#[cfg(test)]
pub(crate) use appended::journal_of;
pub use appended::{Appended, OwnedRecords, Record};
pub use codec::Unreadable;
pub use extend::Extended;
pub use extension::Extension;
pub use parts::decode_state;
pub use writeback::Writeback;

pub const ENCODING: u32 = 33;

pub const COMPACTED: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalSummary<'a> {
    pub machine: &'a str,
    pub events: u32,
    pub last: Option<EventId>,
}

#[derive(Clone, Debug)]
pub struct Encoded {
    pub state: Vec<u8>,
    pub index: Vec<u8>,
    pub texts: Vec<u8>,
}

pub fn sum(bytes: &[u8]) -> ContentSum {
    ContentSum::of(bytes)
}

#[derive(Clone, Debug)]
pub struct Projection {
    pub(crate) state: State,
    pub(crate) heads: Vec<EventId>,
    pub(crate) ids: BTreeSet<EventId>,
    pub(crate) lengths: HashMap<String, u32>,
    pub(crate) lasts: HashMap<String, EventId>,
    pub(crate) tails: HashMap<String, EventId>,
    pub(crate) superseded: HashSet<EventId>,
    pub(crate) open: bool,
    pub(crate) compacted: usize,
    pub(crate) kept: Option<std::sync::Arc<parts::Kept>>,
    pub(crate) added: Vec<EventId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Causes {
    pub ids: Vec<EventId>,
    pub waits: bool,
    pub predecessor: Option<EventId>,
    pub predecessor_waits: bool,
    pub broken: bool,
}

pub fn project(journal: Journal) -> Result<Projection, KeySpace> {
    project_with(journal, 0, |_| {})
}

pub fn project_with(
    mut journal: Journal,
    spare: usize,
    prepare: fn(&[crate::replay::Group<'_>]),
) -> Result<Projection, KeySpace> {
    let settled = journal.settled_view();
    let ids: BTreeSet<EventId> = settled.events().keys().copied().collect();
    let lengths = (settled.order().iter())
        .map(|(machine, ids)| (machine.clone(), position(ids.len())))
        .collect();
    let lasts = (settled.order().iter())
        .filter_map(|(machine, ids)| Some((machine.clone(), *ids.iter().max()?)))
        .collect();
    let (mut state, replayed, heads) =
        replayed(journal, crate::replay::Schedule { spare, prepare })?;
    let tails = state.knowledge.predecessors();
    let open = state.pending.is_empty() && !replayed.unsettled;
    state.knowledge = state.knowledge.kept(&retained(&state, &heads, &tails));
    state.knowledge_scope = crate::state::KnowledgeScope::Retained;
    let compacted = state.knowledge.events.len();
    Ok(Projection {
        state,
        heads,
        ids,
        lengths,
        lasts,
        tails,
        superseded: replayed.superseded,
        open,
        compacted,
        kept: None,
        added: Vec::new(),
    })
}

impl Projection {
    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn into_state(self) -> State {
        self.state
    }

    pub fn heads(&self) -> &[EventId] {
        &self.heads
    }

    pub fn placed_heads(&self) -> &[EventId] {
        &self.state.placed_heads
    }

    pub fn causes_for(&self, machine: &str) -> Causes {
        let ids = self.heads.clone();
        let knowledge = &self.state.knowledge;
        let predecessor = (self.tails.get(machine).copied())
            .filter(|tail| !ids.contains(tail) && knowledge.misses_predecessor(machine, &ids));
        let waits = ids.iter().any(|head| knowledge.waits(*head));
        let predecessor_waits = predecessor.is_some_and(|tail| knowledge.waits(tail));
        Causes {
            ids,
            waits,
            predecessor,
            predecessor_waits,
            broken: knowledge.last_broke_chain(machine),
        }
    }

    pub fn event_ids(&self) -> &BTreeSet<EventId> {
        &self.ids
    }

    /// True for events applied by replay, even if a later edit changed their effect.
    pub fn applied(&self, id: EventId) -> bool {
        self.ids.contains(&id) && !self.state().unapplied.contains(&id)
    }

    pub fn event_count(&self) -> usize {
        self.ids.len()
    }

    pub fn journals(&self) -> Vec<JournalSummary<'_>> {
        let mut out: Vec<JournalSummary<'_>> = (self.lengths.iter())
            .map(|(machine, length)| JournalSummary {
                machine: machine.as_str(),
                events: *length,
                last: self.lasts.get(machine).copied(),
            })
            .collect();
        out.sort_unstable_by(|a, b| a.machine.cmp(b.machine));
        out
    }

    pub fn known(&self) -> usize {
        self.state.knowledge.events.len()
    }

    pub fn retains(&self, event: EventId) -> bool {
        self.state.holds(event)
    }

    pub fn compacted(&self) -> usize {
        self.compacted
    }

    pub fn compaction_due(&self) -> bool {
        let since = self.known().saturating_sub(self.compacted);
        since.saturating_mul(COMPACTED) > self.compacted
    }

    pub fn extendable(&self) -> bool {
        self.open
    }

    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }

    pub(crate) fn placed(&mut self, places: &[(EventId, TextPlace)]) {
        for (uid, place) in places {
            if let Some(issue) = self.state.issues.get_mut(uid)
                && matches!(issue.texts, Texts::Here)
            {
                issue.texts = Texts::Read(*place);
            }
        }
    }
}

impl State {
    pub fn wanted_texts(
        &self,
        uids: impl IntoIterator<Item = EventId>,
    ) -> Vec<(EventId, TextPlace)> {
        let mut named = HashSet::new();
        let mut out: Vec<(EventId, TextPlace)> = (uids.into_iter())
            .filter(|uid| named.insert(*uid))
            .filter_map(|uid| match &self.issues.get(&uid)?.texts {
                Texts::There(stored) => Some((uid, stored.place)),
                _ => None,
            })
            .collect();
        out.sort_by_key(|(_, place)| place.at);
        out
    }

    pub fn all_wanted_texts(&self) -> Vec<(EventId, TextPlace)> {
        self.wanted_texts(self.issues.keys().copied())
    }

    pub fn placed_text_bytes(&self) -> u64 {
        (self.issues.values())
            .map(|issue| match &issue.texts {
                Texts::Read(place) => u64::from(place.len),
                Texts::There(stored) => u64::from(stored.place.len),
                Texts::Here => 0,
            })
            .sum()
    }

    pub fn write_texts_anew(&mut self) -> bool {
        if !self.issues.values().all(|issue| issue.texts.here()) {
            return false;
        }
        for issue in self.issues.values_mut() {
            issue.texts = Texts::Here;
        }
        true
    }

    pub fn read_texts(
        &mut self,
        uid: EventId,
        place: TextPlace,
        bytes: &[u8],
    ) -> Result<(), Unreadable> {
        let issue = self.issues.read_in(&uid).ok_or(Unreadable("an issue"))?;
        if issue.texts.here() {
            return Ok(());
        }
        if u32::try_from(bytes.len()).ok() != Some(place.len) || sum(bytes) != place.sum {
            return Err(Unreadable("damaged texts"));
        }
        read_texts(issue, bytes, place)
    }
}

fn retained(
    state: &State,
    heads: &[EventId],
    tails: &HashMap<String, EventId>,
) -> HashSet<EventId> {
    let mut kept = named(state);
    kept.extend(heads.iter().copied());
    kept.extend(tails.values().copied());
    kept
}

fn named(state: &State) -> HashSet<EventId> {
    names(state).collect()
}

fn names(state: &State) -> impl Iterator<Item = EventId> + '_ {
    state.issues.values().flat_map(|issue| {
        let texts = match &issue.texts {
            Texts::There(stored) => Some(stored),
            _ => None,
        };
        let texts = (texts.into_iter()).flat_map(|stored| stored.tags.iter());
        let writers = issue
            .reg
            .iter()
            .flat_map(crate::state::Register::ids)
            .chain(texts.flat_map(|(_, ids)| ids.iter().copied()))
            .chain(
                issue
                    .labels
                    .tags()
                    .values()
                    .flat_map(|tags| tags.iter().copied()),
            )
            .chain(
                issue
                    .dep_tags
                    .values()
                    .flat_map(|tags| tags.iter().map(|(id, _)| *id)),
            )
            .chain(
                issue
                    .retracted
                    .values()
                    .flat_map(|removals| removals.iter().copied()),
            )
            .chain(issue.claim.as_ref().map(|claim| claim.id))
            .chain(issue.provisional_claims.iter().map(|offline| offline.id))
            .chain(issue.work.causal_events());
        // A create can be the writer of every field, label and imported edge.
        std::iter::once(issue.uid).chain(writers.filter(move |id| *id != issue.uid))
    })
}

#[cfg(test)]
pub(crate) fn asked(state: &State) -> HashSet<EventId> {
    (state.issues.values())
        .flat_map(|issue| state_codec::asked(issue))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
