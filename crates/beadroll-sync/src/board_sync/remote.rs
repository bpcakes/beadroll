//! What a board needs from the place it is published on, whatever carries it there.

use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::BoardManifest;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{Memo, SegmentDigest};

use crate::error::Error;

#[derive(Debug)]
pub(crate) enum BoardBuiltTree {
    Unchanged,
    Changed {
        tree: Oid,
        digests: BTreeMap<String, SegmentDigest>,
    },
}

#[derive(Debug)]
pub(crate) enum BoardPushResult {
    Ok,
    Rejected,
    Refused {
        message: String,
    },
    Uncertain {
        message: String,
        error: Option<Error>,
    },
    FailedBeforeStart(Error),
}

/// A published board, as one command sees it.
///
/// A version is the whole board at one moment, and knows the version it was made from. No two
/// attempts to publish give the same name, even to the same content, or one would be settled by
/// the other. Nor is the name a counter: a remote restored from a backup would give the same number
/// to another version, and a store would replace what it has not seen. Content always goes by the
/// id that git gives a blob of it, so that a store can tell which segments it has without asking.
///
/// `segment`, `stage` and `commit` are called under ws.lock, where nothing may wait for a network.
pub(crate) trait BoardRemote {
    /// The version published now, or none when the board is gone. A copy that lags behind may not
    /// answer this: a push whose fate is open would be judged by a version from before it, and be
    /// forgotten while it can still land.
    ///
    /// Brings along what `listing` and `segment` are then asked for, after checking that it belongs
    /// to this board and has its id. That the remote still holds the rest has to be checked too,
    /// since the store may confirm what only it has left.
    fn current(&mut self) -> Result<Option<Oid>, Error>;

    fn listing(&mut self, version: &Oid) -> Result<Vec<TreeEntry>, Error>;

    fn segment(&mut self, version: &Oid, content: &Oid) -> Result<Vec<u8>, Error>;

    /// Whether `version` is `earlier`, or was made from it.
    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error>;

    /// What the board says it is, in the version that `current` returned.
    fn manifest(&mut self) -> Result<BoardManifest, Error>;

    /// The replicas that the version listed last has a place for, even one without segments.
    fn replicas(&mut self) -> BTreeSet<ReplicaId>;

    /// Sets a board without any segments aside, to be the first version.
    fn stage_empty(&mut self, manifest: &BoardManifest) -> Result<Oid, Error>;

    /// Sets the store's segments aside to be published in place of those of `version`. What the
    /// store appends later is not among them.
    fn stage(&mut self, version: &Oid) -> Result<BoardBuiltTree, Error>;

    /// Names the version that `publish` is to send, which has to be on record by then. Only the
    /// first one has no parent.
    fn commit(&mut self, parent: Option<&Oid>, staged: &Oid) -> Result<Oid, Error>;

    /// Publishes `version` if `replaces` is still the current one, or if there still is none. The
    /// answer claims only what is certain:
    /// - `Ok`: it is stored so that a crash does not lose it, even if by an earlier delivery of
    ///   the same request.
    /// - `Rejected`: it was not published, and another round may help.
    /// - `Refused`: it was not published, and trying again will not help.
    /// - `FailedBeforeStart`: nothing of it was sent, or nothing was stored.
    /// - `Uncertain`: anything else, such as no answer or a commit that itself failed.
    fn publish(&mut self, version: &Oid, replaces: Option<&Oid>) -> BoardPushResult;

    /// What is known of the store's own files without reading them again.
    fn memo(&mut self) -> &mut Memo;

    /// How messages name the remote, without its secrets.
    fn shown(&self) -> String;

    // The rest is for a remote that keeps a copy of the board on this machine.

    /// Readies that copy, before the publication is marked dirty.
    fn ready(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// The version that this machine fetched or published last.
    fn last_seen(&mut self) -> Option<Oid> {
        None
    }

    /// Lists a version fetched earlier, unless this machine has seen another since.
    fn reuse(&mut self, _version: &Oid) -> Result<Option<Vec<TreeEntry>>, Error> {
        Ok(None)
    }

    fn keep(&mut self, _version: &Oid) -> Result<(), Error> {
        Ok(())
    }

    fn reload_memo(&mut self) {}

    fn save_memo(&mut self) {}

    fn rebuild(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// Where a rebuild put the damaged copy.
    fn rebuilt(&self) -> Option<String> {
        None
    }

    fn maintain(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

    /// Whether the last fetch failed because what is published cannot be this board.
    fn found_another_board(&mut self) -> bool {
        false
    }

    /// What to do about a refusal, if that is known.
    fn refusal_hint(&self) -> Option<String> {
        None
    }

    /// What the remote said when it last turned a push down, to end a message with.
    fn conflict_detail(&self) -> String {
        String::new()
    }
}
