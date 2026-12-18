use super::super::super::ancestry::PlacedKind;
use super::super::super::digest::{StandInFlag, compute_ancestry_digest};
use super::super::super::state::BoardProjection;
use super::{BoardHistoricalGraph, LocalBucket, SettledLocal, VerifyMemo};
use crate::id::EventId;

impl BoardHistoricalGraph {
    /// Verify transitively (fail-closed) that `root` and every ancestor in `surviving` match
    /// unambiguous local/archived history with no UUID-replacement fork conflict.
    pub fn is_verified_surviving(&mut self, root: EventId, surviving: &BoardProjection) -> bool {
        self.ensure_settled();
        let target_digest = surviving.history_digest();
        if self.verified_history_digest != Some(target_digest) {
            self.verified_memo.clear();
            self.verified_history_digest = Some(target_digest);
        }
        enum Frame {
            Enter(EventId),
            Finish(EventId),
        }
        let mut stack = vec![Frame::Enter(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(id) => {
                    if self.verified_memo.contains_key(&id) {
                        continue;
                    }
                    let Some(placed) = surviving.ancestry().get(id) else {
                        self.verified_memo.insert(id, VerifyMemo::Unverified);
                        continue;
                    };
                    self.verified_memo.insert(id, VerifyMemo::Computing);
                    stack.push(Frame::Finish(id));
                    for &dep in placed.deps.iter().rev() {
                        if !self.verified_memo.contains_key(&dep) {
                            stack.push(Frame::Enter(dep));
                        }
                    }
                }
                Frame::Finish(id) => {
                    let verdict = self.verify_single_node(id, surviving);
                    self.verified_memo.insert(id, verdict);
                }
            }
        }
        self.verified_memo.get(&root) == Some(&VerifyMemo::Verified)
    }

    pub(super) fn fork_variants_compatible(&self, id: EventId, settled: &SettledLocal) -> bool {
        let Some(fork_variants) = self.fork_home.get(&id) else {
            return true;
        };
        match self.local_home.get(&id) {
            Some(LocalBucket::Conflict { variants }) => fork_variants.iter().all(|(digest, fv)| {
                variants
                    .get(digest)
                    .is_some_and(|cv| cv.deps.as_ref() == fv.deps.as_ref())
            }),
            _ => fork_variants.iter().all(|(&digest, fv)| {
                digest == settled.content_digest && fv.deps.as_ref() == settled.deps.as_ref()
            }),
        }
    }

    fn verify_single_node(&self, id: EventId, surviving: &BoardProjection) -> VerifyMemo {
        if self.blocked_cyclic.contains(&id) {
            return VerifyMemo::Unverified;
        }
        let Some(placed) = surviving.ancestry().get(id) else {
            return VerifyMemo::Unverified;
        };
        let mut dep_digests = Vec::with_capacity(placed.deps.len());
        for &dep in &placed.deps {
            if self.verified_memo.get(&dep) != Some(&VerifyMemo::Verified) {
                return VerifyMemo::Unverified;
            }
            let Some(d) = surviving.ancestry().ancestry_digest(dep) else {
                return VerifyMemo::Unverified;
            };
            dep_digests.push(d);
        }
        dep_digests.sort_unstable();

        if let Some(settled) = self.settled_cache.get(&id) {
            let expected_stand_in = placed.kind == PlacedKind::StandIn;
            let actual_stand_in = settled.stand_in == StandInFlag::StandIn;
            if expected_stand_in != actual_stand_in
                || settled.deps.as_ref() != placed.deps.as_ref()
                || !self.fork_variants_compatible(id, settled)
            {
                return VerifyMemo::Unverified;
            }
            let expected =
                compute_ancestry_digest(&settled.content_digest, &dep_digests, settled.stand_in);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        if let Some(fork_variants) = self.fork_home.get(&id)
            && fork_variants.len() == 1
            && let Some((&digest, only)) = fork_variants.iter().next()
        {
            if placed.kind == PlacedKind::StandIn || only.deps.as_ref() != placed.deps.as_ref() {
                return VerifyMemo::Unverified;
            }
            let expected = compute_ancestry_digest(&digest, &dep_digests, StandInFlag::Normal);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        VerifyMemo::Unverified
    }
}
