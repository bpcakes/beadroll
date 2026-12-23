//! A board that three stores publish, over git or over a server, and what the two leave behind.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::code::Code;
use beadroll_git::{Deadline, Oid};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, SegmentDigest, UncertainPush, board_segment_files, layout,
    read, relative,
};
use beadroll_test_support::{executable, git_command};

use super::super::exchange::OnStore;
use super::super::pull::{LockBudget, pull_board_from};
use super::super::tests_support::{
    BoardSetup, TestDir, append_line, detached_settings, remote_tip,
};
use super::super::*;
use super::server::{Fate, Segments, Server, ServerRemote, name_of_segments, name_of_version};

pub(super) const STORES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Append(usize),
    Exchange(usize),
    /// After a pull, whose version it starts from.
    PullAndExchange(usize),
    Pull(usize),
    /// Another store appends and exchanges before the first one publishes.
    Overtaken(usize, usize),
    Refused(usize),
    AnswerLost(usize),
    LostOnTheWay(usize),
    Unreachable(usize),
    Delete,
    Restore,
    RollBack,
}

enum Place {
    Git(PathBuf),
    Server(RefCell<Server>),
}

pub(super) struct Published {
    place: Place,
    homes: Vec<PathBuf>,
    pub(super) stores: Vec<BoardStore>,
    setup: BoardSetup,
    deleted: Option<Oid>,
    appended: usize,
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
        attempts: Option<u32>,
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
    pub(super) journals: BTreeMap<String, String>,
    pub(super) recorded: Option<Digests>,
    synced: bool,
    pub(super) marker: Option<Marker>,
    pub(super) dirty: bool,
}

#[derive(Debug, PartialEq)]
pub(super) struct Left {
    pub(super) stores: Vec<OnDisk>,
    pub(super) published: Option<Segments>,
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

impl Published {
    fn over(server: impl FnOnce(Oid) -> Option<Server>) -> Self {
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
            Some(server) => Place::Server(RefCell::new(server)),
            None => Place::Git(setup.remote.clone()),
        };
        Self {
            place,
            homes,
            stores: vec![*init.store, *joined.store, *third.store],
            setup,
            deleted: None,
            appended: 0,
            _dir: dir,
        }
    }

    pub(super) fn append(&mut self, store: usize) {
        self.appended += 1;
        let line = format!(r#"{{"v":2,"id":"{}-by-{store}"}}"#, self.appended);
        append_line(&self.stores[store], &line);
    }

    pub(super) fn exchange(
        &self,
        store: &BoardStore,
        seeded: Option<SeededTip>,
        mut before_publishing: impl FnMut(),
    ) -> Answered {
        let attempts_differ = seeded.is_some();
        let observe = |_: &BoardBinding, _: Option<&()>| before_publishing();
        let validator = &mut NoopBoardValidator;
        let ended = match &self.place {
            Place::Git(_) => {
                exchange_board_observed(store, validator, seeded, Deadline::Never, observe)
            }
            Place::Server(server) => {
                let transport = store.lock_transport(Deadline::Never, None).unwrap();
                let remote = &mut ServerRemote::new(server, store);
                let never = Deadline::Never;
                OnStore::new(&transport, remote, validator, observe, never, None).exchange(seeded)
            }
        };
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
                    // A seed that is out of date costs git a rejected push, and the server
                    // nothing, since it remembers no version to start from.
                    attempts: (!attempts_differ).then_some(done.attempts),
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
                let budget = LockBudget::Until(Deadline::Never);
                pull_board_from(remote, &transport, validator, budget)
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

    fn unreachable(&self, store: usize) -> Answered {
        let packed = self.setup.remote.join("packed-refs");
        match &self.place {
            Place::Git(_) => std::fs::write(&packed, "not a list of refs\n").unwrap(),
            Place::Server(server) => server.borrow_mut().reachable = false,
        }
        let answered = self.exchange_once(store);
        match &self.place {
            Place::Git(_) => std::fs::remove_file(&packed).unwrap(),
            Place::Server(server) => server.borrow_mut().reachable = true,
        }
        answered
    }

    fn point_ref(&self, args: &[&str]) {
        let mut git = git_command();
        git.arg("--git-dir").arg(&self.setup.remote);
        assert!(git.arg("update-ref").args(args).status().unwrap().success());
    }

    fn take(&mut self, step: Step) -> Option<Answered> {
        match step {
            Step::Append(store) => self.append(store),
            Step::Exchange(store) => {
                return Some(self.exchange_once(store));
            }
            Step::PullAndExchange(store) => {
                let seeded = self.pull(&self.stores[store]).map(|done| done.seeded_tip());
                self.append(store);
                return Some(self.exchange(&self.stores[store], seeded.ok(), || {}));
            }
            Step::Pull(store) => {
                return Some(match self.pull(&self.stores[store]) {
                    Ok(done) => {
                        assert_eq!(&done.binding, self.stores[store].initial_binding());
                        assert!(self.still_includes(&done.tip), "{done:?}");
                        Answered::Pulled {
                            told: Told {
                                pulled: done.pulled,
                                progress: done.progress,
                                forks: self.all_named(&done.forks),
                                warnings: Vec::new(),
                                rebuilt: done.rebuilt,
                            },
                            uncertain: done.uncertain,
                        }
                    }
                    Err(error) => Answered::Failed {
                        code: error.code(),
                        publication: None,
                        told: None,
                    },
                });
            }
            Step::Overtaken(store, by) => {
                self.append(store);
                self.append(by);
                let mut overtakes = true;
                return Some(self.exchange(&self.stores[store], None, || {
                    if std::mem::take(&mut overtakes) {
                        self.exchange_once(by);
                    }
                }));
            }
            Step::Refused(store) => return Some(self.exchange_meeting(store, Fate::Refused)),
            Step::AnswerLost(store) => {
                return Some(self.exchange_meeting(store, Fate::AnswerLost));
            }
            Step::LostOnTheWay(store) => {
                return Some(self.exchange_meeting(store, Fate::LostOnTheWay));
            }
            Step::Unreachable(store) => return Some(self.unreachable(store)),
            Step::Delete => {
                let deleted = match &self.place {
                    Place::Git(remote) => {
                        let tip = remote_tip(remote, DEFAULT_BOARD_REF);
                        self.point_ref(&["-d", DEFAULT_BOARD_REF]);
                        tip
                    }
                    Place::Server(server) => server.borrow_mut().delete(),
                };
                self.deleted = deleted.or(self.deleted.take());
            }
            Step::Restore => {
                let tip = self.deleted.take()?;
                match &self.place {
                    Place::Git(_) => self.point_ref(&[DEFAULT_BOARD_REF, tip.as_str()]),
                    Place::Server(server) => server.borrow_mut().restore(tip),
                }
            }
            Step::RollBack => match &self.place {
                Place::Git(remote) => {
                    let earlier = format!("{DEFAULT_BOARD_REF}^");
                    if let Some(earlier) = remote_tip(remote, &earlier) {
                        self.point_ref(&[DEFAULT_BOARD_REF, earlier.as_str()]);
                    }
                }
                Place::Server(server) => server.borrow_mut().roll_back(),
            },
        }
        None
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
            Place::Server(_) => {
                let segments = name_of_segments(&ids, replaces.format());
                assert_eq!(push.commit_oid, name_of_version(&segments, &replaces));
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
        let published = match &self.place {
            Place::Git(remote) => {
                let tip = remote_tip(remote, DEFAULT_BOARD_REF);
                tip.map(|tip| segments_in(remote, &tip))
            }
            Place::Server(server) => server.borrow().segments().cloned(),
        };
        Left {
            stores: self
                .stores
                .iter()
                .map(|store| self.on_disk(store))
                .collect(),
            published: published.map(|segments| self.by_name(segments)),
        }
    }
}

/// The answer of each step, and what the stores and the remote held after it.
fn taken(mut board: Published, steps: &[Step]) -> Vec<(Option<Answered>, Left)> {
    let take = |step: &Step| (board.take(*step), board.left());
    steps.iter().map(take).collect()
}

pub(super) fn over_a_server() -> Published {
    Published::over(|tip| Some(Server::with_empty_board(tip)))
}

pub(super) fn agree_on(steps: &[Step]) -> Left {
    let (git, server) = std::thread::scope(|threads| {
        let server = threads.spawn(|| taken(over_a_server(), steps));
        let git = taken(Published::over(|_| None), steps);
        (git, server.join().unwrap())
    });
    for (at, (over_server, over_git)) in server.iter().zip(&git).enumerate() {
        assert_eq!(over_server, over_git, "after {:?}", &steps[..=at]);
    }
    git.into_iter().next_back().unwrap().1
}
