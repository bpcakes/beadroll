mod ancestry;
mod message;
mod state;
mod validate;

use std::collections::{BTreeMap, BTreeSet};

use super::ancestry::{BoardAncestry, PlacedKind};
use super::digest::Digest128;
use super::event::{BoardDiagnostic, TroubleKind};
use super::state::BoardProjection;
use crate::id::{EventId, ReplicaId};
use crate::projection::codec::{Reader, Unreadable, Writer};
use crate::state::ContentSum;
use crate::time::MAX_MILLIS;
use ancestry::{read_ancestry, write_ancestry};
use message::{read_message, write_message};
use state::{read_thread, write_thread};
use validate::validate_thread_messages;

const MAGIC: &[u8; 4] = b"BRBD";
pub const BOARD_PROJECTION_ENCODING: u32 = 2;
const HEADER_LEN: usize = 4 + 4 + 16;

struct ReplicaMetadata {
    replica_last: BTreeMap<ReplicaId, EventId>,
    chain_breaks: BTreeMap<ReplicaId, Vec<EventId>>,
}

impl BoardProjection {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        write_ancestry(&mut w, &self.ancestry);
        write_digest128(&mut w, self.history_digest);
        w.ids(self.pending.iter());

        w.count(self.replica_last.len());
        for (&replica, &id) in &self.replica_last {
            write_replica(&mut w, replica);
            w.id(id);
        }

        w.count(self.chain_breaks.len());
        for (&replica, breaks) in &self.chain_breaks {
            write_replica(&mut w, replica);
            w.ids(breaks.iter());
        }

        w.count(self.threads.len());
        for thread in self.threads.values() {
            write_thread(&mut w, thread);
        }

        w.count(self.messages.len());
        for msg in self.messages.values() {
            write_message(&mut w, msg);
        }

        w.count(self.diagnostics.len());
        for diag in &self.diagnostics {
            write_diagnostic(&mut w, diag);
        }

        let payload = w.finish();
        let checksum = ContentSum::of(&payload);
        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&BOARD_PROJECTION_ENCODING.to_le_bytes());
        out.extend_from_slice(checksum.as_bytes());
        out.extend_from_slice(&payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Unreadable> {
        let header = bytes.get(..HEADER_LEN).ok_or(Unreadable("board header"))?;
        if &header[..4] != MAGIC {
            return Err(Unreadable("board magic"));
        }
        let ver_bytes: [u8; 4] = header[4..8]
            .try_into()
            .map_err(|_| Unreadable("board version"))?;
        if u32::from_le_bytes(ver_bytes) != BOARD_PROJECTION_ENCODING {
            return Err(Unreadable("board encoding"));
        }
        let sum_bytes: [u8; 16] = header[8..24]
            .try_into()
            .map_err(|_| Unreadable("board checksum"))?;
        let payload = bytes.get(HEADER_LEN..).ok_or(Unreadable("board payload"))?;
        if ContentSum::of(payload) != ContentSum::from_bytes(sum_bytes) {
            return Err(Unreadable("damaged board projection"));
        }

        let mut r = Reader::new(payload);
        let ancestry = read_ancestry(&mut r)?;
        let history_digest = read_digest128(&mut r)?;
        let pending = r.ids()?;
        if !strictly_ascending(&pending)
            || pending
                .iter()
                .any(|id| id.millis() > MAX_MILLIS || ancestry.contains(*id))
        {
            return Err(Unreadable("board pending"));
        }
        if history_digest != ancestry.compute_history_digest(&pending) {
            return Err(Unreadable("board history digest"));
        }

        let replica_meta = read_replica_metadata(&mut r, &ancestry, &pending)?;

        let thread_count = r.count()?;
        let mut threads = BTreeMap::new();
        for _ in 0..thread_count {
            let thread = read_thread(&mut r, &ancestry)?;
            if threads.insert(thread.uid, thread).is_some() {
                return Err(Unreadable("duplicate board thread"));
            }
        }

        let message_count = r.count()?;
        let mut messages = BTreeMap::new();
        for _ in 0..message_count {
            let msg = read_message(&mut r, &ancestry, &threads)?;
            if messages.insert(msg.uid, msg).is_some() {
                return Err(Unreadable("duplicate board message"));
            }
        }
        validate_thread_messages(&ancestry, &threads, &messages)?;

        let diag_count = r.count()?;
        let mut diagnostics = Vec::with_capacity(diag_count.min(8));
        for _ in 0..diag_count {
            diagnostics.push(read_diagnostic(&mut r)?);
        }

        r.done()?;

        let mut projection = Self {
            ancestry,
            history_digest,
            pending,
            replica_last: replica_meta.replica_last,
            chain_breaks: replica_meta.chain_breaks,
            threads,
            messages,
            diagnostics,
            thread_ids: Default::default(),
            reply_ids: Default::default(),
        };
        projection.rebuild_short_ids();
        Ok(projection)
    }
}

fn read_replica_metadata(
    r: &mut Reader<'_>,
    ancestry: &BoardAncestry,
    pending: &[EventId],
) -> Result<ReplicaMetadata, Unreadable> {
    let replica_last_count = r.count()?;
    let mut replica_last = BTreeMap::new();
    for _ in 0..replica_last_count {
        let replica = read_replica(r)?;
        let id = r.id()?;
        if let Some(node) = ancestry.get(id) {
            if node.replica.is_some_and(|rep| rep != replica) {
                return Err(Unreadable("board replica last owner"));
            }
        } else if pending.binary_search(&id).is_err() {
            return Err(Unreadable("board replica last"));
        }
        if replica_last.insert(replica, id).is_some() {
            return Err(Unreadable("duplicate board replica"));
        }
    }
    let chain_break_count = r.count()?;
    let mut chain_breaks = BTreeMap::new();
    for _ in 0..chain_break_count {
        let replica = read_replica(r)?;
        if !replica_last.contains_key(&replica) {
            return Err(Unreadable("board chain break replica"));
        }
        let breaks = r.ids()?;
        if breaks.is_empty() {
            return Err(Unreadable("board chain break"));
        }
        let mut seen = BTreeSet::new();
        for &id in &breaks {
            let Some(node) = ancestry.get(id) else {
                return Err(Unreadable("board chain break"));
            };
            if node.replica.is_some_and(|rep| rep != replica) || !seen.insert(id) {
                return Err(Unreadable("board chain break"));
            }
        }
        if chain_breaks.insert(replica, breaks).is_some() {
            return Err(Unreadable("duplicate board chain break"));
        }
    }
    let mut prev_by_replica: BTreeMap<ReplicaId, EventId> = BTreeMap::new();
    for (ev_id, node) in ancestry.placed_events() {
        let Some(rep) = node.replica else {
            continue;
        };
        let Some(&last_id) = replica_last.get(&rep) else {
            return Err(Unreadable("missing board replica last"));
        };
        if !chain_breaks.contains_key(&rep) {
            if node.kind == PlacedKind::StandIn {
                return Err(Unreadable("board stand-in requires chain break"));
            }
            if let Some(prev_id) = prev_by_replica.insert(rep, ev_id)
                && !ancestry.reaches(ev_id, prev_id)
            {
                return Err(Unreadable("board replica chain broken"));
            }
            if ancestry.contains(last_id) && !ancestry.reaches_or_eq(last_id, ev_id) {
                return Err(Unreadable("board replica last stale"));
            }
        }
    }
    Ok(ReplicaMetadata {
        replica_last,
        chain_breaks,
    })
}

pub(super) fn strictly_ascending(ids: &[EventId]) -> bool {
    ids.windows(2).all(|pair| matches!(pair, [a, b] if a < b))
}

pub(super) fn write_digest128(w: &mut Writer, digest: Digest128) {
    w.copy(digest.as_bytes());
}

pub(super) fn read_digest128(r: &mut Reader<'_>) -> Result<Digest128, Unreadable> {
    Ok(Digest128::from_bytes(r.content_sum()?.into_bytes()))
}

pub(super) fn write_replica(w: &mut Writer, replica: ReplicaId) {
    w.text(replica.as_str());
}

pub(super) fn read_replica(r: &mut Reader<'_>) -> Result<ReplicaId, Unreadable> {
    ReplicaId::parse(&r.text()?).ok_or(Unreadable("a replica"))
}

fn write_diagnostic(w: &mut Writer, diag: &BoardDiagnostic) {
    w.byte(match diag.kind {
        TroubleKind::Invalid => 0,
        TroubleKind::Quarantined => 1,
        TroubleKind::Flaw => 2,
    });
    w.optional_id(diag.event);
    w.optional_id(diag.target);
    w.optional_text(diag.origin.as_deref());
    w.text(&diag.problem);
}

fn read_diagnostic(r: &mut Reader<'_>) -> Result<BoardDiagnostic, Unreadable> {
    let kind = match r.byte()? {
        0 => TroubleKind::Invalid,
        1 => TroubleKind::Quarantined,
        2 => TroubleKind::Flaw,
        _ => return Err(Unreadable("board diagnostic kind")),
    };
    Ok(BoardDiagnostic {
        kind,
        event: r.optional_id()?,
        target: r.optional_id()?,
        origin: r.optional_text()?,
        problem: r.text()?,
    })
}
