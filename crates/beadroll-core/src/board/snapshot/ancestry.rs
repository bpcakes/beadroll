use std::collections::BTreeMap;

use indexmap::{IndexMap, IndexSet};

use super::super::ancestry::{BoardAncestry, BoardChainId, BoardSetId, PlacedEvent, PlacedKind};
use super::{read_digest128, read_replica, strictly_ascending, write_digest128, write_replica};
use crate::id::EventId;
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

    w.count(ancestry.last_chain.len());
    for (&replica, &chain) in &ancestry.last_chain {
        write_replica(w, replica);
        w.number(u64::from(chain.as_u32()));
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
        chain_lengths.push(r.small()?);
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

    let last_count = r.count()?;
    let mut last_chain = BTreeMap::new();
    for _ in 0..last_count {
        let replica = read_replica(r)?;
        let chain = BoardChainId::from_raw(r.small()?);
        if chain.index() >= chain_lengths.len() {
            return Err(Unreadable("board last chain"));
        }
        if last_chain.insert(replica, chain).is_some() {
            return Err(Unreadable("duplicate board last chain"));
        }
    }

    let events = read_placed_events(r, &chain_lengths, &sets, positions.len())?;

    let placed_frontier = r.ids()?;
    if !strictly_ascending(&placed_frontier)
        || placed_frontier.iter().any(|id| !events.contains_key(id))
    {
        return Err(Unreadable("board frontier"));
    }

    Ok(BoardAncestry {
        events,
        sets,
        positions,
        chain_lengths,
        last_chain,
        placed_frontier,
    })
}

fn read_placed_events(
    r: &mut Reader<'_>,
    chain_lengths: &[u32],
    sets: &IndexSet<Box<[BoardChainId]>>,
    positions_len: usize,
) -> Result<IndexMap<EventId, PlacedEvent>, Unreadable> {
    let event_count = r.count()?;
    let mut events: IndexMap<EventId, PlacedEvent> = IndexMap::with_capacity(event_count.min(8));
    for _ in 0..event_count {
        let id = r.id()?;
        let replica = if r.flag()? {
            Some(read_replica(r)?)
        } else {
            None
        };
        let deps = r.ids()?;
        if !strictly_ascending(&deps) || deps.iter().any(|dep| !events.contains_key(dep)) {
            return Err(Unreadable("board ancestry deps"));
        }
        let chain = BoardChainId::from_raw(r.small()?);
        let pos = r.small()?;
        let chain_len = chain_lengths
            .get(chain.index())
            .copied()
            .ok_or(Unreadable("board event chain"))?;
        if pos >= chain_len {
            return Err(Unreadable("board event chain position"));
        }
        let clock_set = BoardSetId::from_raw(r.small()?);
        let clock_len = sets
            .get_index(clock_set.index())
            .ok_or(Unreadable("board clock set"))?
            .len();
        let clock_start = r.index()?;
        let clock_end = clock_start
            .checked_add(clock_len)
            .ok_or(Unreadable("board clock span"))?;
        if clock_end > positions_len {
            return Err(Unreadable("board clock positions"));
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
        if events
            .insert(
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
            )
            .is_some()
        {
            return Err(Unreadable("duplicate board ancestry event"));
        }
    }
    Ok(events)
}
