//! What a fetch found and what a merge brought in, each bound to the [`Link`] that made it: a
//! merge takes only a head this link fetched, and a publish only a head this link merged.
//!
//! The binding is to the link's own rebuilds as well: its [`Link::rebuild`] sets `sync.git` aside,
//! and a head fetched or merged before it names objects the new repository may not hold, so it is
//! refused (`IO`) like one from another link. Another link or process that rebuilds the same
//! `sync.git` is not seen here, and needs not be: objects are named by their content, so one the
//! new repository holds is the same object, and a head's commit, tree or listed blob it lacks
//! fails its merge or publish (`GIT_ERROR`, or `SYNC_REPO_DAMAGED` where the check reads it)
//! before anything is pushed.

use super::Link;
use crate::error::Error;

/// What [`Link::fetch`] found at the coordination ref: its head, or that nobody has published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedHead {
    link_id: u64,
    tip: Option<FetchedTip>,
}

impl FetchedHead {
    pub(super) fn empty(link_id: u64) -> Self {
        Self { link_id, tip: None }
    }

    pub(super) fn with_tip(link_id: u64, tip: FetchedTip) -> Self {
        Self {
            link_id,
            tip: Some(tip),
        }
    }

    pub(super) fn require_link(&self, link: &Link<'_>) -> Result<(), Error> {
        link.require_link("FetchedHead", self.link_id)
    }

    /// The head, when the remote has the coordination ref.
    pub fn tip(&self) -> Option<&FetchedTip> {
        self.tip.as_ref()
    }

    /// Whether the remote has the coordination ref.
    pub fn is_some(&self) -> bool {
        self.tip.is_some()
    }

    /// Whether nobody has published: the remote has no coordination ref.
    pub fn is_none(&self) -> bool {
        self.tip.is_none()
    }

    /// The object the coordination ref names ([`FetchedTip::ref_oid`]), when there is one.
    pub fn ref_oid(&self) -> Option<&str> {
        self.tip().map(FetchedTip::ref_oid)
    }

    /// The journal commit ([`FetchedTip::commit_oid`]), when there is one.
    pub fn commit_oid(&self) -> Option<&str> {
        self.tip().map(FetchedTip::commit_oid)
    }
}

/// A head of the coordination ref, fetched into `sync.git` and its manifest checked. Only
/// [`Link::fetch`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedTip {
    ref_oid: String,
    commit_oid: String,
}

impl FetchedTip {
    pub(super) fn new(ref_oid: String, commit_oid: String) -> Self {
        Self {
            ref_oid,
            commit_oid,
        }
    }

    /// The object the coordination ref names, as `git ls-remote` shows it: the journal commit, or
    /// an annotated tag of it.
    pub fn ref_oid(&self) -> &str {
        &self.ref_oid
    }

    /// The journal commit, which holds `manifest.json` and `events/`: what the ref names, peeled.
    pub fn commit_oid(&self) -> &str {
        &self.commit_oid
    }
}

/// That [`Link::merge`] brought a fetched head into the store (or found the remote without one),
/// which [`Link::publish`] asks for: a commit is only ever pushed onto a head whose journals the
/// store already holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedTip {
    link_id: u64,
    tip: Option<FetchedTip>,
    pulled: i64,
}

impl MergedTip {
    pub(super) fn new(link: &Link<'_>, tip: Option<&FetchedTip>, pulled: i64) -> Self {
        Self {
            link_id: link.link_id,
            tip: tip.cloned(),
            pulled,
        }
    }

    pub(crate) fn require_link(&self, link: &Link<'_>) -> Result<(), Error> {
        link.require_link("MergedTip", self.link_id)
    }

    /// The head that was merged, or `None` when the remote had no coordination ref.
    pub fn tip(&self) -> Option<&FetchedTip> {
        self.tip.as_ref()
    }

    /// How many events the merge brought into the store.
    pub fn pulled(&self) -> i64 {
        self.pulled
    }
}
