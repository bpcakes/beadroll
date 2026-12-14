use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::projection::{Appended, Extended, Projection, Record};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_store::{Workspace, extend_appended, load_journal, read_texts};

use super::deferred::Deferred;
use crate::error::Error;

#[derive(Debug, Default)]
pub(super) enum Materialized {
    Projected {
        projection: Box<Projection>,
        applied: usize,
        #[cfg(test)]
        drop_probe: Option<super::tests::DropProbe>,
    },
    #[default]
    ReplayNeeded,
    Replayed {
        state: Box<State>,
        applied: usize,
        #[cfg(test)]
        drop_probe: Option<super::tests::DropProbe>,
    },
}

impl Materialized {
    pub(super) fn projected(projection: Projection) -> Self {
        Self::Projected {
            projection: Box::new(projection),
            applied: 0,
            #[cfg(test)]
            drop_probe: None,
        }
    }

    pub(super) fn applied(&self) -> usize {
        match self {
            Self::Projected { applied, .. } | Self::Replayed { applied, .. } => *applied,
            Self::ReplayNeeded => 0,
        }
    }

    pub(super) fn ensure<'a>(
        &mut self,
        ws: &Workspace,
        replica: ReplicaId,
        emitted: impl ExactSizeIterator<Item = &'a Record> + Clone,
        deferred: Option<&Deferred>,
    ) -> Result<(), Error> {
        let count = emitted.len();
        match self {
            Self::Projected { applied, .. } | Self::Replayed { applied, .. }
                if *applied >= count =>
            {
                return Ok(());
            }
            _ => {}
        }
        match std::mem::take(self) {
            Self::Projected {
                projection,
                applied,
                #[cfg(test)]
                drop_probe,
            } if projection.extendable() => {
                let records = Appended::read_records(&mut emitted.clone().skip(applied).cloned());
                if let Extended::Applied(projection) = extend_appended(ws, *projection, records)? {
                    *self = Self::Projected {
                        projection,
                        applied: count,
                        #[cfg(test)]
                        drop_probe,
                    };
                    return Ok(());
                }
            }
            replaced => replaced.set_aside(deferred),
        }
        *self = Self::replayed(ws, replica, emitted)?;
        Ok(())
    }

    pub(super) fn hydrate<'a>(
        &mut self,
        ws: &Workspace,
        replica: ReplicaId,
        emitted: impl ExactSizeIterator<Item = &'a Record> + Clone,
        uids: impl IntoIterator<Item = EventId>,
        deferred: Option<&Deferred>,
    ) -> Result<(), Error> {
        self.ensure(ws, replica, emitted.clone(), deferred)?;
        let ok = match self {
            Self::Projected { projection, .. } => read_texts(ws, projection.state_mut(), uids),
            Self::Replayed { .. } => true,
            Self::ReplayNeeded => false,
        };
        if !ok {
            let replayed = Self::replayed(ws, replica, emitted)?;
            std::mem::replace(self, replayed).set_aside(deferred);
        }
        Ok(())
    }

    fn replayed<'a>(
        ws: &Workspace,
        replica: ReplicaId,
        emitted: impl ExactSizeIterator<Item = &'a Record>,
    ) -> Result<Self, Error> {
        let applied = emitted.len();
        let mut journal = load_journal(ws)?;
        for record in emitted {
            journal.add(record.value.clone(), replica.as_str(), "", record.order);
        }
        Ok(Self::Replayed {
            state: Box::new(replay(journal)?),
            applied,
            #[cfg(test)]
            drop_probe: None,
        })
    }

    fn set_aside(self, deferred: Option<&Deferred>) {
        if let Some(deferred) = deferred {
            deferred.defer_materialized(self);
        }
    }

    pub(super) fn state(&self) -> Result<&State, Error> {
        match self {
            Self::Projected { projection, .. } => Ok(projection.state()),
            Self::Replayed { state, .. } => Ok(state),
            Self::ReplayNeeded => Err(Error::Validation("no state".to_owned())),
        }
    }

    pub(super) fn into_state(self) -> Result<State, Error> {
        match self {
            Self::Projected { projection, .. } => Ok(projection.into_state()),
            Self::Replayed { state, .. } => Ok(*state),
            Self::ReplayNeeded => Err(Error::Validation("no state".to_owned())),
        }
    }
}
