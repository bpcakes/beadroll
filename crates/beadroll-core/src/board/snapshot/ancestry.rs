use indexmap::{IndexMap, IndexSet};

use super::super::ancestry::{
    BoardAncestry, BoardChainId, BoardSetId, ClockScratch, PlacedEvent, PlacedKind,
    reached_in_clock,
};
use super::{read_digest128, read_replica, strictly_ascending, write_digest128, write_replica};
use crate::projection::codec::{Reader, Unreadable, Writer};

pub(super) fn write_ancestry(w: &mut Writer, ancestry: &BoardAncestry) {
    w.count(ancestry.chain_lengths.len());
    for &len in &ancestry.chain_lengths {
        w.number(u64::from(len));
    }

    w.count(ancestry.sets.len());
    for set in &ancestry.sets {
        w.count(set.len());
        for &chain in set.iter() {
            w.number(u64::from(chain.as_u32()));
        }
    }

    w.count(ancestry.positions.len());
    for &pos in &ancestry.positions {
        w.number(u64::from(pos));
    }

    w.count(ancestry.events.len());
    for (&id, node) in &ancestry.events {
        w.id(id);
        match node.replica {
            None => w.byte(0),
            Some(rep) => {
                w.byte(1);
                write_replica(w, rep);
            }
        }
        w.ids(node.deps.iter());
        w.number(u64::from(node.chain.as_u32()));
        w.number(u64::from(node.pos));
        w.number(u64::from(node.clock_set.as_u32()));
        w.count(node.clock_start);
        write_digest128(w, node.ancestry_digest);
        match node.kind {
            PlacedKind::Applied => w.byte(0),
            PlacedKind::Checkpoint => w.byte(1),
            PlacedKind::StandIn => w.byte(2),
            PlacedKind::Flaw { target } => {
                w.byte(3);
                w.optional_id(target);
            }
        }
    }

    w.ids(ancestry.placed_frontier.iter());
}

pub(super) fn read_ancestry(r: &mut Reader<'_>) -> Result<BoardAncestry, Unreadable> {
    let chain_count = r.count()?;
    let mut chain_lengths = Vec::with_capacity(chain_count.min(8));
    for _ in 0..chain_count {
        let len = r.small()?;
        if len == 0 {
            return Err(Unreadable("empty board chain"));
        }
        chain_lengths.push(len);
    }

    let set_count = r.count()?;
    let mut sets = IndexSet::with_capacity(set_count.min(8));
    for _ in 0..set_count {
        let len = r.count()?;
        let mut chains = Vec::with_capacity(len.min(8));
        for _ in 0..len {
            let chain = BoardChainId::from_raw(r.small()?);
            if chain.index() >= chain_lengths.len() {
                return Err(Unreadable("board chain set"));
            }
            if chains.last().is_some_and(|prev| *prev >= chain) {
                return Err(Unreadable("unsorted board chain set"));
            }
            chains.push(chain);
        }
        if !sets.insert(chains.into_boxed_slice()) {
            return Err(Unreadable("duplicate board chain set"));
        }
    }

    let pos_count = r.count()?;
    let mut positions = Vec::with_capacity(pos_count.min(8));
    for _ in 0..pos_count {
        positions.push(r.small()?);
    }

    let mut ancestry = BoardAncestry {
        events: IndexMap::new(),
        sets,
        positions,
        chain_lengths,
        placed_frontier: Vec::new(),
    };
    read_and_verify_events(r, &mut ancestry)?;

    let placed_frontier = r.ids()?;
    if placed_frontier != ancestry.expected_frontier() {
        return Err(Unreadable("board frontier"));
    }
    ancestry.placed_frontier = placed_frontier;
    Ok(ancestry)
}

fn read_and_verify_events(
    r: &mut Reader<'_>,
    ancestry: &mut BoardAncestry,
) -> Result<(), Unreadable> {
    let event_count = r.count()?;
    ancestry.events.reserve(event_count.min(8));
    let mut seen_len = vec![0u32; ancestry.chain_lengths.len()];
    let mut scratch = ClockScratch::default();

    for _ in 0..event_count {
        let id = r.id()?;
        if ancestry.events.contains_key(&id) {
            return Err(Unreadable("duplicate board ancestry event"));
        }
        let replica = if r.flag()? {
            Some(read_replica(r)?)
        } else {
            None
        };
        let deps = r.ids()?;
        if !strictly_ascending(&deps) || deps.iter().any(|dep| !ancestry.events.contains_key(dep)) {
            return Err(Unreadable("board ancestry deps"));
        }
        let chain = BoardChainId::from_raw(r.small()?);
        let pos = r.small()?;
        let chain_len = ancestry
            .chain_lengths
            .get(chain.index())
            .copied()
            .ok_or(Unreadable("board event chain"))?;
        let expected_pos = seen_len
            .get(chain.index())
            .copied()
            .ok_or(Unreadable("board event chain"))?;
        if pos != expected_pos || pos >= chain_len {
            return Err(Unreadable("board event chain position"));
        }
        let clock_set = BoardSetId::from_raw(r.small()?);
        let clock_chains = ancestry
            .sets
            .get_index(clock_set.index())
            .ok_or(Unreadable("board clock set"))?;
        let clock_start = r.index()?;
        let clock_end = clock_start
            .checked_add(clock_chains.len())
            .ok_or(Unreadable("board clock span"))?;
        let clock_positions = ancestry
            .positions
            .get(clock_start..clock_end)
            .ok_or(Unreadable("board clock positions"))?;

        ancestry.gather_full_clock(&deps, &mut scratch);
        let expected_prev = pos.checked_sub(1);
        if reached_in_clock(&scratch.clock, chain) != expected_prev {
            return Err(Unreadable("board chain causality"));
        }
        if let Ok(idx) = scratch.clock.binary_search_by_key(&chain, |(c, _)| *c) {
            scratch.clock.remove(idx);
        }
        let clock_matches = clock_chains.len() == scratch.clock.len()
            && clock_chains
                .iter()
                .copied()
                .zip(clock_positions.iter().copied())
                .eq(scratch.clock.iter().copied());
        if !clock_matches {
            return Err(Unreadable("board clock mismatch"));
        }

        let ancestry_digest = read_digest128(r)?;
        let kind = match r.byte()? {
            0 => PlacedKind::Applied,
            1 => PlacedKind::Checkpoint,
            2 => PlacedKind::StandIn,
            3 => PlacedKind::Flaw {
                target: r.optional_id()?,
            },
            _ => return Err(Unreadable("board placed kind")),
        };

        if let Some(slot) = seen_len.get_mut(chain.index()) {
            *slot = slot.saturating_add(1);
        }
        ancestry.events.insert(
            id,
            PlacedEvent {
                replica,
                deps: deps.into_boxed_slice(),
                chain,
                pos,
                clock_set,
                clock_start,
                ancestry_digest,
                kind,
            },
        );
    }

    if seen_len != ancestry.chain_lengths {
        return Err(Unreadable("board chain lengths"));
    }
    Ok(())
}
