use std::collections::BTreeSet;

use super::super::event::{ActorMeta, BoardEvent, BoardOp, EncodeError, encode_board_event};
use super::super::grammar::BOARD_MAX_DEPS;
use super::RekeyContext;
use crate::id::EventId;

pub(super) struct EncodedRecovered {
    pub(super) event: BoardEvent,
    pub(super) encoded: Vec<u8>,
    pub(super) staged_lines: Vec<Vec<u8>>,
    pub(super) staged_checkpoints: Vec<EventId>,
}

#[derive(Default)]
struct StagedCheckpoints {
    lines: Vec<Vec<u8>>,
    ids: Vec<EventId>,
    id_set: BTreeSet<EventId>,
}

pub(super) fn encode_recovered_batch(
    orig_ms: u64,
    base_deps: &[EventId],
    actor: &ActorMeta,
    op: BoardOp,
    ctx: &RekeyContext<'_>,
    mint_id: &mut impl FnMut(u64) -> EventId,
) -> Result<EncodedRecovered, String> {
    let mut offset = 0usize;
    let mut staged = StagedCheckpoints::default();
    let mut current_pred = ctx.last_new_id;

    while (base_deps.len() - offset) + usize::from(current_pred.is_some()) > BOARD_MAX_DEPS {
        let take_count = if current_pred.is_some() {
            BOARD_MAX_DEPS - 1
        } else {
            BOARD_MAX_DEPS
        };
        let end = offset + take_count;
        let mut cp_deps: Vec<EventId> = base_deps[offset..end].to_vec();
        offset = end;
        if let Some(pred) = current_pred {
            cp_deps.push(pred);
        }
        cp_deps.sort_unstable();
        cp_deps.dedup();
        let cp_id = emit_rekey_checkpoint(orig_ms, cp_deps, actor, ctx, &mut staged, mint_id)
            .ok_or_else(|| "could not mint or encode rekey checkpoint".to_owned())?;
        current_pred = Some(cp_id);
    }

    let mut final_deps: Vec<EventId> = base_deps[offset..].to_vec();
    if let Some(pred) = current_pred {
        final_deps.push(pred);
    }
    final_deps.sort_unstable();
    final_deps.dedup();

    let mut event = BoardEvent {
        id: mint_unique_id(orig_ms, ctx, &staged.id_set, mint_id)?,
        replica: ctx.new_replica,
        deps: final_deps,
        actor: actor.clone(),
        op,
    };
    let encoded = match encode_board_event(&event) {
        Ok(bytes) => bytes,
        Err(EncodeError::LineTooLarge { .. }) if event.deps.len() > 1 => {
            let compact_deps = std::mem::take(&mut event.deps);
            let cp_id =
                emit_rekey_checkpoint(orig_ms, compact_deps, actor, ctx, &mut staged, mint_id)
                    .ok_or_else(|| {
                        "could not mint or encode size-compaction rekey checkpoint".to_owned()
                    })?;
            event.deps = vec![cp_id];
            event.id = mint_unique_id(orig_ms, ctx, &staged.id_set, mint_id)?;
            encode_board_event(&event)
                .map_err(|err| format!("could not re-encode recovered event: {err}"))?
        }
        Err(err) => return Err(format!("could not re-encode recovered event: {err}")),
    };

    Ok(EncodedRecovered {
        event,
        encoded,
        staged_lines: staged.lines,
        staged_checkpoints: staged.ids,
    })
}

fn emit_rekey_checkpoint(
    orig_ms: u64,
    cp_deps: Vec<EventId>,
    actor: &ActorMeta,
    ctx: &RekeyContext<'_>,
    staged: &mut StagedCheckpoints,
    mint_id: &mut impl FnMut(u64) -> EventId,
) -> Option<EventId> {
    let cp_id = mint_unique_id(orig_ms, ctx, &staged.id_set, mint_id).ok()?;
    // Keep inert checkpoint metadata strictly bounded (`actor.name` <= 64 bytes) so compaction
    // checkpoints up to `BOARD_MAX_DEPS` always fit regardless of optional `actor` fields.
    let cp_event = BoardEvent {
        id: cp_id,
        replica: ctx.new_replica,
        deps: cp_deps,
        actor: ActorMeta::named(&actor.name),
        op: BoardOp::Checkpoint,
    };
    let bytes = encode_board_event(&cp_event).ok()?;
    staged.lines.push(bytes);
    staged.ids.push(cp_id);
    staged.id_set.insert(cp_id);
    Some(cp_id)
}

fn mint_unique_id(
    orig_ms: u64,
    ctx: &RekeyContext<'_>,
    staged_checkpoints: &BTreeSet<EventId>,
    mint_id: &mut impl FnMut(u64) -> EventId,
) -> Result<EventId, String> {
    for _ in 0..64 {
        let id = mint_id(orig_ms);
        if !ctx.surviving.ancestry().contains(id)
            && !ctx.pending_ids.contains(&id)
            && !ctx.history.contains_id(id)
            && !ctx.candidate_ids.contains(&id)
            && !ctx.used_ids.contains(&id)
            && !staged_checkpoints.contains(&id)
        {
            return Ok(id);
        }
    }
    Err("could not mint a unique event id after 64 attempts".to_owned())
}
