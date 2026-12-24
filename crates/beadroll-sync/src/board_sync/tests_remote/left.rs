//! What the commands of stores leave on their disks and on the remote.

use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{ObjectFormat, ObjectKind, Oid, object_id};
use beadroll_store::{
    BoardMeta, BoardStore, SegmentDigest, UncertainPush, board_segment_files, layout, read,
    relative,
};
use beadroll_test_support::plumbing_in;

use super::super::tests_support::remote_tip;
use super::board::{Place, Published};
use super::server::Segments;

pub(super) type Journals = BTreeMap<String, String>;
type Digests = BTreeMap<String, SegmentDigest>;

/// A push on record. A version goes by what it holds, since each remote names its own.
#[derive(Debug, PartialEq)]
pub(super) struct Marker {
    attempted: Digests,
    pub(super) replaces: Segments,
}

/// What one store has on disk. Replicas go by the number of their store.
#[derive(Debug, PartialEq)]
pub(super) struct OnDisk {
    /// Of the ids in its binding.
    format: ObjectFormat,
    /// Where it appends.
    own: String,
    pub(super) journals: Journals,
    pub(super) recorded: Option<Digests>,
    synced: bool,
    pub(super) marker: Option<Marker>,
    pub(super) dirty: bool,
}

#[derive(Debug, PartialEq)]
pub(super) struct Left {
    pub(super) stores: Vec<OnDisk>,
    pub(super) published: Option<Segments>,
    /// Of the ids of what is published.
    format: Option<ObjectFormat>,
    /// How many versions led to the published one, with it.
    versions: usize,
    appended: Journals,
}

pub(super) fn own_segment(store: &BoardStore) -> String {
    format!("events/{}/000001.jsonl", store.initial_binding().replica)
}

fn digest_of(text: &str, format: ObjectFormat) -> SegmentDigest {
    SegmentDigest {
        len: text.len() as u64,
        oid: object_id(ObjectKind::Blob, text.as_bytes(), format),
    }
}

impl Left {
    /// At any time a store has all that it appended itself, and nobody has what no store did.
    fn check(&self) {
        for store in &self.stores {
            let own = &store.own;
            assert_eq!(store.journals.get(own), self.appended.get(own), "{own}");
            for (path, text) in &store.journals {
                assert!(self.appended[path].starts_with(text), "{path}, for {own}");
            }
        }
        for (path, id) in self.published.iter().flatten() {
            let (all, format) = (&self.appended[path], self.format.unwrap());
            let mut ends = all.match_indices('\n').map(|(at, _)| at + 1);
            assert!(
                ends.any(|end| digest_of(&all[..end], format).oid == *id),
                "{path}"
            );
        }
    }

    /// Every store and the remote have all that was ever appended, and nothing is left to do.
    pub(super) fn assert_settled(&self) {
        let format = self.format.unwrap();
        let digest = |(path, text): (&String, &String)| (path.clone(), digest_of(text, format));
        let digests: Digests = self.appended.iter().map(digest).collect();
        let ids = digests.iter().map(|(path, digest)| (path, &digest.oid));
        assert!(ids.eq(self.published.iter().flatten()), "{self:?}");
        for store in &self.stores {
            assert_eq!(store.format, format);
            assert_eq!(store.journals, self.appended);
            assert_eq!(store.recorded.as_ref(), Some(&digests));
            assert!(store.marker.is_none() && !store.dirty, "{store:?}");
        }
    }
}

/// The journal segments in a commit.
fn segments_in(git_dir: &Path, commit: &Oid) -> Segments {
    let listed = plumbing_in(git_dir, &["ls-tree", "-r", commit.as_str()], None);
    (listed.lines())
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, path)| path.starts_with("events/"))
        .map(|(object, path)| {
            let oid = object.rsplit(' ').next().and_then(Oid::parse);
            (path.to_owned(), oid.unwrap())
        })
        .collect()
}

fn versions_in(git_dir: &Path, commit: &Oid) -> usize {
    let counted = plumbing_in(git_dir, &["rev-list", "--count", commit.as_str()], None);
    counted.trim().parse().unwrap()
}

impl Published {
    /// A path with the number of the store in place of its replica.
    pub(super) fn named(&self, path: &str) -> String {
        let mut named = path.to_owned();
        for (replica, name) in &self.replicas {
            named = named.replace(replica.as_str(), name);
        }
        named
    }

    pub(super) fn all_named(&self, paths: &[String]) -> Vec<String> {
        paths.iter().map(|path| self.named(path)).collect()
    }

    fn by_name<T>(&self, segments: BTreeMap<String, T>) -> BTreeMap<String, T> {
        let named = |(path, held): (String, T)| (self.named(&path), held);
        segments.into_iter().map(named).collect()
    }

    pub(super) fn still_includes(&self, version: &Oid) -> bool {
        match &self.place {
            Place::Git(remote) => remote_tip(remote, DEFAULT_BOARD_REF).as_ref() == Some(version),
            Place::Server(server) => server.server().still_includes(version),
        }
    }

    /// The push that a store has on record, which has to be one of its own binding and to name
    /// the version that it would have published.
    fn marker(&self, store: &BoardStore) -> Option<Marker> {
        let push = UncertainPush::read(store.dir()).unwrap()?;
        let binding = store.initial_binding();
        assert_eq!(push.binding_epoch, binding.binding_epoch);
        assert_eq!(push.endpoint, binding.endpoint);
        assert!(push.commit_published.matches_binding(binding));
        let replaces = push.fetched_tip.unwrap();
        let attempted = push.commit_published.segments;
        let ids = (attempted.iter()).map(|(path, digest)| (path.clone(), digest.oid.clone()));
        let ids: Segments = ids.collect();
        // The remote may not have that version any more.
        let replaced = match &self.place {
            Place::Git(_) => {
                let git_dir = store.sync_git_dir();
                let parent = remote_tip(&git_dir, &format!("{}^", push.commit_oid));
                assert_eq!(parent.as_ref(), Some(&replaces));
                assert_eq!(segments_in(&git_dir, &push.commit_oid), ids);
                segments_in(&git_dir, &replaces)
            }
            Place::Server(server) => {
                let meant = (Some(replaces.clone()), ids);
                let server = server.server();
                assert_eq!(*server.named(&push.commit_oid), meant);
                server.segments_of(&replaces).clone()
            }
        };
        Some(Marker {
            attempted: self.by_name(attempted),
            replaces: self.by_name(replaced),
        })
    }

    pub(super) fn on_disk(&self, store: &BoardStore) -> OnDisk {
        let mut journals = BTreeMap::new();
        for file in board_segment_files(store.workspace()).unwrap() {
            let path = relative(store.workspace(), &file);
            let text = String::from_utf8(read(&file).unwrap()).unwrap();
            journals.insert(self.named(&path), text);
        }
        let meta = BoardMeta::read(store.dir()).unwrap();
        let recorded = meta.published_state.map(|recorded| {
            assert!(recorded.matches_binding(store.initial_binding()));
            self.by_name(recorded.segments)
        });
        OnDisk {
            format: store.initial_binding().object_format,
            own: self.named(&own_segment(store)),
            journals,
            recorded,
            synced: meta.last_sync.is_some(),
            marker: self.marker(store),
            dirty: store.dir().join(layout::BOARD_PUBLICATION_DIRTY).exists(),
        }
    }

    pub(super) fn left(&self) -> Left {
        let (tip, published, versions) = match &self.place {
            Place::Git(remote) => {
                let tip = remote_tip(remote, DEFAULT_BOARD_REF);
                let published = tip.as_ref().map(|tip| segments_in(remote, tip));
                let versions = tip.as_ref().map_or(0, |tip| versions_in(remote, tip));
                (tip, published, versions)
            }
            Place::Server(server) => {
                let server = server.server();
                let (published, versions) = (server.segments().cloned(), server.versions().count());
                (server.published.clone(), published, versions)
            }
        };
        let left = Left {
            stores: self
                .stores
                .iter()
                .map(|store| self.on_disk(store))
                .collect(),
            published: published.map(|segments| self.by_name(segments)),
            format: tip.as_ref().map(Oid::format),
            versions,
            appended: self.appended.clone(),
        };
        left.check();
        left
    }
}
