use std::collections::BTreeSet;

use super::event::{ActorMeta, BoardEvent, BoardOp, EncodeError, encode_board_event};
use super::grammar::BOARD_MAX_DEPS;
use crate::id::{EventId, ReplicaId};

#[derive(Debug)]
pub struct BoardBatch {
    pub event: BoardEvent,
    pub checkpoints: Vec<EventId>,
    pub lines: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Dependencies,
    Size,
    Event,
}

#[derive(Debug, thiserror::Error)]
#[error("{problem}")]
pub struct BatchError {
    stage: Stage,
    problem: Problem,
}

#[derive(Debug, thiserror::Error)]
enum Problem {
    #[error("could not mint a unique board event id after 64 attempts")]
    NoId,
    #[error("cannot encode board checkpoint: {0}")]
    Checkpoint(EncodeError),
    #[error(transparent)]
    Event(EncodeError),
}

impl BatchError {
    pub(super) fn recovery_reason(self) -> String {
        match self.stage {
            Stage::Dependencies => "could not mint or encode rekey checkpoint".to_owned(),
            Stage::Size => "could not mint or encode size-compaction rekey checkpoint".to_owned(),
            Stage::Event => match self.problem {
                Problem::NoId => "could not mint a unique event id after 64 attempts".to_owned(),
                err => format!("could not re-encode recovered event: {err}"),
            },
        }
    }
}

#[derive(Default)]
struct Staged {
    lines: Vec<Vec<u8>>,
    checkpoints: Vec<EventId>,
    used: BTreeSet<EventId>,
}

impl Staged {
    fn next_id(
        &self,
        stage: Stage,
        mint: &mut impl FnMut() -> Option<EventId>,
    ) -> Result<EventId, BatchError> {
        (0..64)
            .filter_map(|_| mint())
            .find(|id| !self.used.contains(id))
            .ok_or(BatchError {
                stage,
                problem: Problem::NoId,
            })
    }

    fn checkpoint(
        &mut self,
        stage: Stage,
        replica: ReplicaId,
        actor: &ActorMeta,
        deps: Vec<EventId>,
        mint: &mut impl FnMut() -> Option<EventId>,
    ) -> Result<EventId, BatchError> {
        let id = self.next_id(stage, mint)?;
        let checkpoint = BoardEvent {
            id,
            replica,
            deps,
            // Optional actor metadata can itself be the reason we need compaction.
            actor: ActorMeta::named(&actor.name),
            op: BoardOp::Checkpoint,
        };
        let line = encode_board_event(&checkpoint).map_err(|err| BatchError {
            stage,
            problem: Problem::Checkpoint(err),
        })?;
        self.lines.push(line);
        self.checkpoints.push(id);
        self.used.insert(id);
        Ok(id)
    }
}

/// Pack sorted, distinct dependencies excluding the predecessor. Each call to `mint`
/// is one attempt, returning `None` if the caller has already reserved the ID.
pub fn encode_board_batch(
    replica: ReplicaId,
    actor: &ActorMeta,
    op: BoardOp,
    mut deps: &[EventId],
    mut predecessor: Option<EventId>,
    mut mint: impl FnMut() -> Option<EventId>,
) -> Result<BoardBatch, BatchError> {
    let mut staged = Staged::default();
    let final_deps = loop {
        let capacity = BOARD_MAX_DEPS - usize::from(predecessor.is_some());
        let (chunk, rest) = deps.split_at(capacity.min(deps.len()));
        let mut batch = Vec::with_capacity(chunk.len() + usize::from(predecessor.is_some()));
        batch.extend_from_slice(chunk);
        batch.extend(predecessor);
        if rest.is_empty() {
            break batch;
        }
        predecessor =
            Some(staged.checkpoint(Stage::Dependencies, replica, actor, batch, &mut mint)?);
        deps = rest;
    };
    let mut event = BoardEvent {
        id: staged.next_id(Stage::Event, &mut mint)?,
        replica,
        deps: final_deps,
        actor: actor.clone(),
        op,
    };
    let mut line = encode_board_event(&event);
    if matches!(line, Err(EncodeError::LineTooLarge { .. })) && event.deps.len() > 1 {
        let deps = std::mem::take(&mut event.deps);
        let id = staged.checkpoint(Stage::Size, replica, actor, deps, &mut mint)?;
        event.deps.push(id);
        event.id = staged.next_id(Stage::Event, &mut mint)?;
        line = encode_board_event(&event);
    }
    staged.lines.push(line.map_err(|err| BatchError {
        stage: Stage::Event,
        problem: Problem::Event(err),
    })?);
    Ok(BoardBatch {
        event,
        checkpoints: staged.checkpoints,
        lines: staged.lines,
    })
}
