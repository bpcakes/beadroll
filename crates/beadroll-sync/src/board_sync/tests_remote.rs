//! The same steps over git and over a server, which must leave the same boards behind.

mod server;
mod storage;

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;
use std::path::PathBuf;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::code::Code;
use beadroll_git::{Deadline, Oid};
use beadroll_store::{BoardMeta, BoardStore, SegmentDigest, UncertainPush, layout, read};
use beadroll_test_support::{executable, git_command};

use super::ack::{ExchangeAccum, FetchMark};
use super::exchange::OnStore;
use super::pull::{LockBudget, pull_board_from};
use super::tests_support::{BoardSetup, TestDir, append_line, detached_settings, remote_tip};
use super::*;
use server::{Fate, Server, ServerRemote};

const STORES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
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

struct Published {
    place: Place,
    homes: Vec<PathBuf>,
    stores: Vec<BoardStore>,
    setup: BoardSetup,
    deleted: Option<Oid>,
    appended: usize,
    _dir: TestDir,
}

/// What a command answered. Text and versions differ between remotes.
#[derive(Debug, PartialEq)]
enum Answered {
    Done {
        moved: (i64, i64),
        progress: MergeProgress,
        forks: Vec<String>,
        attempts: Option<u32>,
    },
    Pulled {
        moved: i64,
        progress: MergeProgress,
        uncertain: UncertainResolution,
    },
    Failed(Code, Option<BoardPublication>),
}

/// What one store has on disk. Replicas go by the number of their store.
#[derive(Debug, PartialEq)]
struct OnDisk {
    journals: BTreeMap<String, String>,
    recorded: Option<BTreeMap<String, SegmentDigest>>,
    unsettled: bool,
    dirty: bool,
}

#[derive(Debug, PartialEq)]
struct Left {
    stores: Vec<OnDisk>,
    published: Option<BTreeMap<String, Oid>>,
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

    fn append(&mut self, store: usize) {
        self.appended += 1;
        let line = format!(r#"{{"v":2,"id":"{}-by-{store}"}}"#, self.appended);
        append_line(&self.stores[store], &line);
    }

    fn exchange(
        &self,
        store: &BoardStore,
        seeded: Option<SeededTip>,
        mut before_publishing: impl FnMut(),
    ) -> Answered {
        let attempts_differ = seeded.is_some();
        let observe = |_: &beadroll_store::BoardBinding, _: Option<&()>| before_publishing();
        let validator = &mut NoopBoardValidator;
        let ended = match &self.place {
            Place::Git(_) => {
                exchange_board_observed(store, validator, seeded, Deadline::Never, observe)
            }
            Place::Server(server) => {
                let transport = store.lock_transport(Deadline::Never, None).unwrap();
                let on = OnStore {
                    store,
                    transport: &transport,
                    binding: transport.binding().clone(),
                    remote: &mut ServerRemote::new(server, store),
                    mark: FetchMark::Untouched,
                    validator,
                    observe,
                    acc: ExchangeAccum::default(),
                    deadline: Deadline::Never,
                    cancel: None,
                };
                on.exchange(seeded)
            }
        };
        match ended {
            Ok(done) => Answered::Done {
                moved: (done.pulled, done.pushed),
                progress: done.progress,
                forks: done.forks.iter().map(|path| self.named(path)).collect(),
                // A seed that is out of date costs git a rejected push, and the server nothing,
                // since it remembers no version to start from.
                attempts: (!attempts_differ).then_some(done.attempts),
            },
            Err(failed) => Answered::Failed(failed.error.code(), Some(failed.publication)),
        }
    }

    fn exchange_once(&self, store: usize) -> Answered {
        self.exchange(&self.stores[store], None, || {})
    }

    fn server(&self) -> RefMut<'_, Server> {
        match &self.place {
            Place::Git(_) => panic!("the board is on git"),
            Place::Server(server) => server.borrow_mut(),
        }
    }

    fn pull(&self, store: &BoardStore) -> Result<BoardPullOutcome<()>, Error> {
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
    fn exchange_meeting(&self, store: usize, fate: Fate) -> Answered {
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
                    Ok(done) => Answered::Pulled {
                        moved: done.pulled,
                        progress: done.progress,
                        uncertain: done.uncertain,
                    },
                    Err(error) => Answered::Failed(error.code(), None),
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

    fn on_disk(&self, store: &BoardStore) -> OnDisk {
        let mut journals = BTreeMap::new();
        for file in beadroll_store::board_segment_files(store.workspace()).unwrap() {
            let path = beadroll_store::relative(store.workspace(), &file);
            let text = String::from_utf8(read(&file).unwrap()).unwrap();
            journals.insert(self.named(&path), text);
        }
        let recorded = BoardMeta::read(store.dir()).unwrap().published_state;
        let named = |(path, digest): (String, SegmentDigest)| (self.named(&path), digest);
        OnDisk {
            journals,
            recorded: recorded.map(|recorded| recorded.segments.into_iter().map(named).collect()),
            unsettled: UncertainPush::read(store.dir()).unwrap().is_some(),
            dirty: store.dir().join(layout::BOARD_PUBLICATION_DIRTY).exists(),
        }
    }

    fn left(&self) -> Left {
        let published = match &self.place {
            Place::Git(remote) => remote_tip(remote, DEFAULT_BOARD_REF).map(|tip| {
                let mut git = git_command();
                git.arg("--git-dir").arg(remote);
                let listed = git.args(["ls-tree", "-r", tip.as_str()]).output().unwrap();
                (String::from_utf8(listed.stdout).unwrap().lines())
                    .filter_map(|line| line.split_once('\t'))
                    .filter(|(_, path)| path.starts_with("events/"))
                    .map(|(object, path)| {
                        let oid = object.rsplit(' ').next().and_then(Oid::parse);
                        (self.named(path), oid.unwrap())
                    })
                    .collect()
            }),
            Place::Server(server) => server.borrow_mut().board().map(|(_, segments)| {
                let named = |(path, oid): (String, Oid)| (self.named(&path), oid);
                segments.into_iter().map(named).collect()
            }),
        };
        Left {
            stores: self
                .stores
                .iter()
                .map(|store| self.on_disk(store))
                .collect(),
            published,
        }
    }
}

/// The answer of each step, and what the stores and the remote held after it.
fn taken(mut board: Published, steps: &[Step]) -> Vec<(Option<Answered>, Left)> {
    let take = |step: &Step| (board.take(*step), board.left());
    steps.iter().map(take).collect()
}

fn over_a_server() -> Published {
    Published::over(|tip| Some(Server::with_empty_board(tip)))
}

fn agree_on(steps: &[Step]) -> Left {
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

use Step::{
    AnswerLost, Append, Delete, Exchange, LostOnTheWay, Overtaken, Pull, PullAndExchange, Refused,
    Restore, RollBack, Unreachable,
};

#[test]
fn stores_exchange_what_they_append() {
    let steps = [Append(0), Exchange(0), Append(1), Exchange(1), Pull(2)];
    let left = agree_on(&steps);
    assert_eq!(left.stores[1].journals, left.stores[2].journals);
    assert_eq!(left.published.unwrap().len(), 2);
}

#[test]
fn a_store_that_is_overtaken_publishes_on_top() {
    let left = agree_on(&[Overtaken(0, 1), Overtaken(1, 0), Exchange(2)]);
    assert_eq!(left.stores[1].journals, left.stores[2].journals);
}

#[test]
fn an_answer_that_is_lost_is_settled_by_the_next_exchange() {
    agree_on(&[Append(0), AnswerLost(0), Append(0), Exchange(0)]);
    agree_on(&[Append(0), AnswerLost(0), Append(1), Exchange(1), Pull(0)]);
    let left = agree_on(&[
        Append(0),
        LostOnTheWay(0),
        Append(1),
        Exchange(1),
        Exchange(0),
    ]);
    assert!(!left.stores[0].unsettled);
    // It may still land, so only the exchange that publishes again can settle it.
    let left = agree_on(&[Append(0), LostOnTheWay(0), Pull(0)]);
    assert!(left.stores[0].unsettled);
}

#[test]
fn a_refused_or_unreachable_store_keeps_what_it_has() {
    agree_on(&[
        Append(0),
        Refused(0),
        Unreachable(0),
        Exchange(0),
        Refused(0),
    ]);
}

#[test]
fn a_board_that_is_gone_or_rolled_back_takes_no_record_with_it() {
    agree_on(&[
        Append(0),
        Exchange(0),
        Delete,
        Exchange(0),
        Pull(1),
        Restore,
        Exchange(1),
    ]);
    let left = agree_on(&[
        Append(0),
        Exchange(0),
        Append(1),
        Exchange(1),
        RollBack,
        Exchange(1),
    ]);
    assert_eq!(left.published.unwrap().len(), 2);
}

#[test]
fn versions_lost_with_a_restored_backup_are_not_taken_for_those_that_replace_them() {
    let left = agree_on(&[
        Append(0),
        Exchange(0),
        Append(1),
        Exchange(1),
        Append(0),
        Exchange(0),
        RollBack,
        RollBack,
        Append(2),
        Exchange(2),
        Append(2),
        Exchange(2),
        Exchange(0),
        Exchange(1),
        Exchange(2),
    ]);
    assert_eq!(left.published.unwrap().len(), 3);
    for store in &left.stores {
        assert_eq!(store.journals, left.stores[0].journals);
    }
}

#[test]
fn an_exchange_may_start_from_what_a_pull_has_seen() {
    agree_on(&[
        Append(0),
        PullAndExchange(0),
        PullAndExchange(1),
        Exchange(0),
    ]);
}

#[test]
fn generated_steps_leave_the_same_boards_over_git_and_over_a_server() {
    for seed in 1..=3 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let mut steps = Vec::new();
        for _ in 0..12 {
            let store = rng.usize(..STORES);
            let other = (store + rng.usize(1..STORES)) % STORES;
            steps.push(match rng.u8(..16) {
                0..=3 => Append(store),
                4..=6 => Exchange(store),
                7 => Pull(store),
                8 => PullAndExchange(store),
                9 | 10 => Overtaken(store, other),
                11 => AnswerLost(store),
                12 => LostOnTheWay(store),
                13 => Refused(store),
                14 => RollBack,
                _ => [Delete, Restore][rng.usize(..2)],
            });
        }
        // Whatever happened, the stores can still agree.
        steps.extend([
            Restore,
            Exchange(0),
            Exchange(1),
            Exchange(2),
            Exchange(0),
            Exchange(1),
        ]);
        let left = agree_on(&steps);
        for store in &left.stores {
            assert_eq!(store.journals, left.stores[0].journals, "{steps:?}");
        }
    }
}
