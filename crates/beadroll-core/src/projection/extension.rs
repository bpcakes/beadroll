use crate::id::EventId;
use crate::state::{KeySpace, TextPlace, TextsGeneration};

use super::appended::{OwnedRecords, ReadableAppended};
use super::{Appended, Extended, Projection, Record, Unreadable};

/// ```compile_fail,E0382
/// use beadroll_core::projection::{Projection, Record};
/// fn change_batch(projection: Projection, mut records: Vec<Record>) {
///     let extension = projection.prepare_extension(records);
///     records.clear();
///     extension.apply();
/// }
/// ```
#[derive(Debug)]
#[must_use = "load the requested texts and apply, or discard the preparation and replay"]
pub struct Extension {
    projection: Projection,
    plan: Plan,
}

#[derive(Debug)]
enum Plan {
    Unchanged,
    Replay,
    TryApply {
        batch: Box<ReadableAppended>,
        wanted: Vec<(EventId, TextPlace)>,
    },
}

impl Plan {
    fn for_nonempty(projection: &Projection, records: impl Into<Appended>) -> Self {
        if !projection.extendable() {
            return Self::Replay;
        }
        let Some(batch) = records.into().into_readable() else {
            return Self::Replay;
        };
        let mut wanted = projection.state.wanted_texts(batch.about(projection));
        wanted.sort_unstable_by_key(|(uid, place)| (place.at, *uid));
        Self::TryApply {
            batch: Box::new(batch),
            wanted,
        }
    }
}

impl Projection {
    pub fn prepare_extension(self, records: Vec<Record>) -> Extension {
        self.prepare((!records.is_empty()).then(|| OwnedRecords::from(records)))
    }

    pub fn prepare_appended(self, records: Appended) -> Extension {
        self.prepare((!records.is_empty()).then_some(records))
    }

    fn prepare(self, nonempty: Option<impl Into<Appended>>) -> Extension {
        let plan = nonempty.map_or(Plan::Unchanged, |records| {
            Plan::for_nonempty(&self, records)
        });
        Extension {
            projection: self,
            plan,
        }
    }
}

impl Extension {
    pub fn texts_file(&self) -> Option<TextsGeneration> {
        self.projection.state.texts_file()
    }

    pub fn wanted_texts(&self) -> &[(EventId, TextPlace)] {
        match &self.plan {
            Plan::Unchanged | Plan::Replay => &[],
            Plan::TryApply { wanted, .. } => wanted,
        }
    }

    pub fn read_texts(
        &mut self,
        uid: EventId,
        place: TextPlace,
        bytes: &[u8],
    ) -> Result<(), Unreadable> {
        let wanted = self.wanted_texts();
        let requested = wanted
            .binary_search_by_key(&(place.at, uid), |(uid, place)| (place.at, *uid))
            .ok()
            .and_then(|at| wanted.get(at));
        if requested != Some(&(uid, place)) {
            return Err(Unreadable("texts outside the prepared extension"));
        }
        self.projection.state.read_texts(uid, place, bytes)
    }

    pub fn apply(self) -> Result<Extended, KeySpace> {
        let (batch, wanted) = match self.plan {
            Plan::Unchanged => return Ok(Extended::Applied(Box::new(self.projection))),
            Plan::Replay => return Ok(Extended::Replay),
            Plan::TryApply { batch, wanted } => (batch, wanted),
        };
        if wanted.iter().any(|(uid, _)| {
            self.projection
                .state
                .issue(*uid)
                .is_none_or(|issue| !issue.texts().here())
        }) {
            return Ok(Extended::Replay);
        }
        self.projection.extend_readable(*batch)
    }
}
