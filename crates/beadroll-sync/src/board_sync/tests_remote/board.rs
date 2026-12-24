//! A board that three stores publish, over git or over a server, and what the two leave behind.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::code::Code;
use beadroll_git::{Deadline, ObjectFormat, ObjectKind, Oid, object_id};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, SegmentDigest, UncertainPush, board_segment_files, layout,
    read, relative,
};
use beadroll_test_support::{executable, git_command};

use super::super::on_store::{LockWait, OnStore};
use super::super::pull::pull_board_from;
use super::super::tests_support::{
    BoardSetup, TestDir, append_line, detached_settings, remote_tip,
};
use super::super::*;
use super::server::{Fate, Segments, Server, ServerRemote};

pub(super) const STORES: usize = 3;

pub(super) enum Place {
    Git(PathBuf),
    Server(Box<RefCell<Server>>),
}

pub(super) struct Published {
    pub(super) place: Place,
    homes: Vec<PathBuf>,
    pub(super) stores: Vec<BoardStore>,
    pub(super) setup: BoardSetup,
    pub(super) deleted: Option<Oid>,
    /// All that the stores have ever appended, kept apart from them.
    appended: Journals,
    events: usize,
    _dir: TestDir,
}

/// What a command tells of its work, however it ends. Its warnings and forks name no remote.
#[derive(Debug, PartialEq)]
pub(super) struct Told {
    pub(super) pulled: i64,
    progress: MergeProgress,
    forks: Vec<String>,
    warnings: Vec<String>,
    rebuilt: Option<String>,
}

/// What a command answered, but for the text of its error.
#[derive(Debug, PartialEq)]
pub(super) enum Answered {
    Done {
        told: Told,
        pushed: i64,
        attempts: u32,
    },
    Pulled {
        told: Told,
        uncertain: UncertainResolution,
    },
    Failed {
        code: Code,
        publication: Option<BoardPublication>,
        told: Option<Told>,
    },
}

type Journals = BTreeMap<String, String>;
type Digests = BTreeMap<String, SegmentDigest>;

/// A push on record. A version goes by what it holds, since each remote names its own.
#[derive(Debug, PartialEq)]
pub(super) struct Marker {
    attempted: Digests,
    replaces: Segments,
}

/// What one store has on disk. Replicas go by the number of their store.
#[derive(Debug, PartialEq)]
pub(super) struct OnDisk {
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
    /// How many versions led to the published one, with it.
    versions: usize,
    appended: Journals,
}

fn own_segment(store: usize) -> String {
    format!("events/{store}/000001.jsonl")
}

fn digest_of(text: &str) -> SegmentDigest {
    SegmentDigest {
        len: text.len() as u64,
        oid: object_id(ObjectKind::Blob, text.as_bytes(), ObjectFormat::Sha1),
    }
}

impl Left {
    /// At any time a store has all that it appended itself, and nobody has what no store did.
    fn check(&self) {
        for (at, store) in self.stores.iter().enumerate() {
            let own = own_segment(at);
            assert_eq!(store.journals.get(&own), self.appended.get(&own), "{own}");
            for (path, text) in &store.journals {
                assert!(
                    self.appended[path].starts_with(text),
                    "{path} on store {at}"
                );
            }
        }
        for (path, id) in self.published.iter().flatten() {
            let all = &self.appended[path];
            let mut ends = all.match_indices('\n').map(|(at, _)| at + 1);
            assert!(ends.any(|end| digest_of(&all[..end]).oid == *id), "{path}");
        }
    }

    /// Every store and the remote have all that was ever appended, and nothing is left to do.
    pub(super) fn assert_settled(&self) {
        let digest = |(path, text): (&String, &String)| (path.clone(), digest_of(text));
        let digests: Digests = self.appended.iter().map(digest).collect();
        let ids = digests.iter().map(|(path, digest)| (path, &digest.oid));
        assert!(ids.eq(self.published.iter().flatten()), "{self:?}");
        for store in &self.stores {
            assert_eq!(store.journals, self.appended);
            assert_eq!(store.recorded.as_ref(), Some(&digests));
            assert!(store.marker.is_none() && !store.dirty, "{store:?}");
        }
    }
}

/// The journal segments in a commit.
fn segments_in(git_dir: &Path, commit: &Oid) -> Segments {
    let mut git = git_command();
    git.arg("--git-dir").arg(git_dir);
    let listed = git.args(["ls-tree", "-r", commit.as_str()]).output();
    let listed = String::from_utf8(listed.unwrap().stdout).unwrap();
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
    let mut git = git_command();
    git.arg("--git-dir").arg(git_dir);
    let counted = git.args(["rev-list", "--count", commit.as_str()]).output();
    let counted = String::from_utf8(counted.unwrap().stdout).unwrap();
    counted.trim().parse().unwrap()
}

impl Published {
    pub(super) fn over(server: impl FnOnce(Oid) -> Option<Server>) -> Self {
        let dir = TestDir::new();
        let (init, joined, setup) = dir.init_board_pair();
        let homes = vec![
            setup.home.clone(),
            dir.peer_home(),
            dir.path().join("home-c"),
        ];
        let third = setup.join_home(&homes[2]);
        let tip = remote_tip(&setup.remote, DEFAULT_BOARD_REF).unwrap();
        let place = match server(tip) {
            Some(server) => Place::Server(Box::new(RefCell::new(server))),
            None => Place::Git(setup.remote.clone()),
        };
        Self {
            place,
            homes,
            stores: vec![*init.store, *joined.store, *third.store],
            setup,
            deleted: None,
            appended: Journals::new(),
            events: 0,
            _dir: dir,
        }
    }

    pub(super) fn append(&mut self, store: usize) {
        self.events += 1;
        let line = format!(r#"{{"v":2,"id":"{}-by-{store}"}}"#, self.events);
        append_line(&self.stores[store], &line);
        let own = self.appended.entry(own_segment(store)).or_default();
        *own = format!("{own}{line}\n");
    }

    pub(super) fn disconnect(&self) {
        match &self.place {
            Place::Git(remote) => {
                std::fs::write(remote.join("packed-refs"), "not a list of refs\n").unwrap();
            }
            Place::Server(server) => server.borrow_mut().cut_off_after(0),
        }
    }

    fn reconnect(&self) {
        match &self.place {
            Place::Git(remote) => drop(std::fs::remove_file(remote.join("packed-refs"))),
            Place::Server(server) => server.borrow_mut().reconnect(),
        }
    }

    /// Reaches the remote again afterwards, whatever cut it off.
    pub(super) fn exchange(
        &self,
        store: &BoardStore,
        seeded: Option<SeededTip>,
        mut before_publishing: impl FnMut(),
    ) -> Answered {
        let observe = |_: &BoardBinding, _: Option<&()>| before_publishing();
        let validator = &mut NoopBoardValidator;
        let ended = match &self.place {
            Place::Git(_) => {
                exchange_board_observed(store, validator, seeded, Deadline::Never, observe)
            }
            Place::Server(server) => {
                let transport = store.lock_transport(Deadline::Never, None).unwrap();
                let remote = &mut ServerRemote::new(server, store);
                let waits = LockWait::Until(Deadline::Never);
                let direction = SyncDirection::Exchange;
                let on = OnStore::new(&transport, remote, validator, observe, waits, direction);
                on.exchange(seeded)
            }
        };
        self.reconnect();
        let binding = store.initial_binding();
        match ended {
            Ok(done) => {
                assert_eq!(&done.binding, binding);
                assert_eq!(done.publication, BoardPublication::Confirmed);
                assert!(self.still_includes(&done.tip), "{done:?}");
                Answered::Done {
                    told: Told {
                        pulled: done.pulled,
                        progress: done.progress,
                        forks: self.all_named(&done.forks),
                        warnings: done.warnings,
                        rebuilt: done.rebuilt,
                    },
                    pushed: done.pushed,
                    attempts: done.attempts,
                }
            }
            Err(failed) => {
                assert_eq!(failed.binding.as_ref(), Some(binding));
                Answered::Failed {
                    code: failed.error.code(),
                    publication: Some(failed.publication),
                    told: Some(Told {
                        pulled: failed.pulled,
                        progress: failed.progress,
                        forks: self.all_named(&failed.forks),
                        warnings: failed.warnings,
                        rebuilt: failed.rebuilt,
                    }),
                }
            }
        }
    }

    pub(super) fn exchange_once(&self, store: usize) -> Answered {
        self.exchange(&self.stores[store], None, || {})
    }

    pub(super) fn server(&self) -> RefMut<'_, Server> {
        match &self.place {
            Place::Git(_) => panic!("the board is on git"),
            Place::Server(server) => server.borrow_mut(),
        }
    }

    pub(super) fn pull(&self, store: &BoardStore) -> Result<BoardPullOutcome<()>, Error> {
        let validator = &mut NoopBoardValidator;
        match &self.place {
            Place::Git(_) => pull_board(store, validator, Deadline::Never),
            Place::Server(server) => {
                let transport = store.lock_transport(Deadline::Never, None).unwrap();
                let remote = &mut ServerRemote::new(server, store);
                let budget = LockWait::Until(Deadline::Never);
                pull_board_from(remote, &transport, validator, budget)
            }
        }
    }

    pub(super) fn pulled(&self, store: usize) -> (Answered, Option<SeededTip>) {
        match self.pull(&self.stores[store]) {
            Ok(done) => {
                assert_eq!(&done.binding, self.stores[store].initial_binding());
                assert!(self.still_includes(&done.tip), "{done:?}");
                let seeded = done.seeded_tip();
                let told = Told {
                    pulled: done.pulled,
                    progress: done.progress,
                    forks: self.all_named(&done.forks),
                    warnings: Vec::new(),
                    rebuilt: done.rebuilt,
                };
                let uncertain = done.uncertain;
                (Answered::Pulled { told, uncertain }, Some(seeded))
            }
            Err(error) => {
                let failed = Answered::Failed {
                    code: error.code(),
                    publication: None,
                    told: None,
                };
                (failed, None)
            }
        }
    }

    /// An exchange whose publication meets `fate`.
    pub(super) fn exchange_meeting(&self, store: usize, fate: Fate) -> Answered {
        let remote = match &self.place {
            Place::Git(remote) => remote,
            Place::Server(server) => {
                server.borrow_mut().fate = fate;
                let answered = self.exchange_once(store);
                server.borrow_mut().fate = Fate::Judged;
                return answered;
            }
        };
        let failpoints = match fate {
            Fate::AnswerLost => Some("push.reply=fail-reply"),
            Fate::LostOnTheWay => Some("publish.result=error(REMOTE_UNREACHABLE)"),
            Fate::Judged | Fate::Refused | Fate::NotStored | Fate::DeliveredTwice => None,
        };
        let settings = detached_settings(&self.homes[store], &self.setup.checkout, failpoints);
        let store = BoardStore::open_alias(settings, "company").unwrap();
        let hook = remote.join("hooks/pre-receive");
        if fate == Fate::Refused {
            std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
            executable(&hook, "#!/bin/sh\nexit 1\n");
        }
        let answered = self.exchange(&store, None, || {});
        let _ = std::fs::remove_file(&hook);
        answered
    }

    /// A path with the number of the store in place of its replica.
    fn named(&self, path: &str) -> String {
        let mut named = path.to_owned();
        for (at, store) in self.stores.iter().enumerate() {
            named = named.replace(store.initial_binding().replica.as_str(), &at.to_string());
        }
        named
    }

    fn all_named(&self, paths: &[String]) -> Vec<String> {
        paths.iter().map(|path| self.named(path)).collect()
    }

    fn by_name<T>(&self, segments: BTreeMap<String, T>) -> BTreeMap<String, T> {
        let named = |(path, held): (String, T)| (self.named(&path), held);
        segments.into_iter().map(named).collect()
    }

    fn segments_of(&self, version: &Oid) -> Segments {
        match &self.place {
            Place::Git(remote) => segments_in(remote, version),
            Place::Server(server) => server.borrow().segments_of(version).clone(),
        }
    }

    fn still_includes(&self, version: &Oid) -> bool {
        match &self.place {
            Place::Git(remote) => remote_tip(remote, DEFAULT_BOARD_REF).as_ref() == Some(version),
            Place::Server(server) => server.borrow().still_includes(version),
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
        match &self.place {
            Place::Git(_) => {
                let git_dir = store.sync_git_dir();
                let parent = remote_tip(&git_dir, &format!("{}^", push.commit_oid));
                assert_eq!(parent.as_ref(), Some(&replaces));
                assert_eq!(segments_in(&git_dir, &push.commit_oid), ids);
            }
            Place::Server(server) => {
                let meant = (replaces.clone(), ids);
                assert_eq!(*server.borrow().named(&push.commit_oid), meant);
            }
        }
        Some(Marker {
            attempted: self.by_name(attempted),
            replaces: self.by_name(self.segments_of(&replaces)),
        })
    }

    fn on_disk(&self, store: &BoardStore) -> OnDisk {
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
            journals,
            recorded,
            synced: meta.last_sync.is_some(),
            marker: self.marker(store),
            dirty: store.dir().join(layout::BOARD_PUBLICATION_DIRTY).exists(),
        }
    }

    pub(super) fn left(&self) -> Left {
        let (published, versions) = match &self.place {
            Place::Git(remote) => match remote_tip(remote, DEFAULT_BOARD_REF) {
                Some(tip) => (Some(segments_in(remote, &tip)), versions_in(remote, &tip)),
                None => (None, 0),
            },
            Place::Server(server) => {
                let server = server.borrow();
                (server.segments().cloned(), server.versions().count())
            }
        };
        let left = Left {
            stores: self
                .stores
                .iter()
                .map(|store| self.on_disk(store))
                .collect(),
            published: published.map(|segments| self.by_name(segments)),
            versions,
            appended: self.appended.clone(),
        };
        left.check();
        left
    }
}

pub(super) fn over_a_server() -> Published {
    Published::over(|tip| Some(Server::with_empty_board(tip)))
}
