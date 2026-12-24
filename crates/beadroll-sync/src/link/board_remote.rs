use beadroll_git::{Oid, TreeEntry};
use beadroll_store::Memo;

use super::{BoardBuiltTree, BoardPushResult, Link};
use crate::board_sync::remote::BoardRemote;
use crate::error::Error;
use crate::synchronise::conflict_detail;

/// A board on a git remote: a version is a commit, and `sync.git` keeps a copy.
impl BoardRemote for Link<'_> {
    fn current(&mut self) -> Result<Option<Oid>, Error> {
        self.fetch_readied()
    }

    fn listing(&mut self, version: &Oid) -> Result<Vec<TreeEntry>, Error> {
        Link::listing(self, version)
    }

    fn segment(&mut self, version: &Oid, content: &Oid) -> Result<Vec<u8>, Error> {
        self.blob(version, content)
    }

    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error> {
        self.is_ancestor(earlier, version)
    }

    fn stage(&mut self, version: &Oid) -> Result<BoardBuiltTree, Error> {
        self.build_board_tree(version)
    }

    fn commit(&mut self, parent: &Oid, staged: &Oid) -> Result<Oid, Error> {
        self.build_board_commit(Some(parent), staged, "sync")
    }

    fn publish(&mut self, version: &Oid, replaces: Option<&Oid>) -> BoardPushResult {
        self.push_board_commit(version, replaces)
    }

    fn memo(&mut self) -> &mut Memo {
        Link::memo(self)
    }

    fn shown(&self) -> String {
        self.url_text()
    }

    fn ready(&mut self) -> Result<(), Error> {
        self.ready_fetch()
    }

    fn last_seen(&mut self) -> Option<Oid> {
        self.remote_ref_tip().ok().flatten()
    }

    fn reuse(&mut self, version: &Oid) -> Result<Option<Vec<TreeEntry>>, Error> {
        self.prepare_board_repository()?;
        if self.remote_ref_tip()?.as_ref() != Some(version) || !self.has_commit(version)? {
            return Ok(None);
        }
        match self.check_board_manifest(version) {
            Ok(()) => Ok(Some(Link::listing(self, version)?)),
            Err(err) if matches!(err, Error::SyncRepoDamaged(_)) || err.interrupted() => Err(err),
            Err(_) => Ok(None),
        }
    }

    fn keep(&mut self, version: &Oid) -> Result<(), Error> {
        self.keep_published_board(version)
    }

    fn reload_memo(&mut self) {
        Link::reload_memo(self);
    }

    fn save_memo(&mut self) {
        Link::save_memo(self);
    }

    fn rebuild(&mut self) -> Result<(), Error> {
        Link::rebuild(self)
    }

    fn rebuilt(&self) -> Option<String> {
        self.rebuilt.clone()
    }

    fn maintain(&mut self) -> Result<bool, Error> {
        self.maintain_board()
    }

    fn found_another_board(&mut self) -> bool {
        self.take_board_format_mismatch()
    }

    fn conflict_detail(&self) -> String {
        conflict_detail(self)
    }
}
