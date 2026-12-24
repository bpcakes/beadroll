//! The steps that boards take over git and over a server.

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::published::MANIFEST;
use beadroll_git::{ObjectFormat, Oid};
use beadroll_test_support::{git_command, plumbing_in};

use super::super::init::init_board_by;
use super::super::tests_support::{
    TestDir, default_init_req, detached_settings, init_remote, remote_tip,
};
use super::board::{Answered, Place, Published, over_a_server, over_git};
use super::left::Left;
use super::server::Fate;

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
    /// The connection is lost between the fetch and the publication.
    CutOff(usize),
    Delete,
    /// Another board is made where this one was.
    ReplacedByAnother,
    /// The same, between the fetch and the publication of a store.
    ReplacedMeanwhile(usize),
    /// Brings back what was deleted or replaced by another board.
    Restore,
    RollBack,
    /// The store is forgotten, if that is safe, and another one joins in its place.
    Rejoin(usize),
    Rebind(usize),
}

impl Published {
    fn point_ref(&self, args: &[&str]) {
        let mut git = git_command();
        git.arg("--git-dir").arg(&self.setup.remote);
        assert!(git.arg("update-ref").args(args).status().unwrap().success());
    }

    fn delete(&self) -> Option<Oid> {
        match &self.place {
            Place::Git(remote) => {
                let tip = remote_tip(remote, DEFAULT_BOARD_REF);
                self.point_ref(&["-d", DEFAULT_BOARD_REF]);
                tip
            }
            Place::Server(server) => server.server().delete(),
        }
    }

    pub(super) fn roll_back(&self) {
        match &self.place {
            Place::Git(remote) => {
                let earlier = format!("{DEFAULT_BOARD_REF}^");
                if let Some(earlier) = remote_tip(remote, &earlier) {
                    self.point_ref(&[DEFAULT_BOARD_REF, earlier.as_str()]);
                }
            }
            Place::Server(server) => server.server().roll_back(),
        }
    }

    /// The board starts over with the same manifest, but with ids of another format.
    pub(super) fn start_over_in(&self, format: ObjectFormat) {
        let remote = match &self.place {
            Place::Git(remote) => remote,
            Place::Server(server) => return server.server().start_over_in(format),
        };
        let manifest = format!("{DEFAULT_BOARD_REF}:{MANIFEST}");
        let manifest = plumbing_in(remote, &["cat-file", "blob", &manifest], None);
        std::fs::remove_dir_all(remote).unwrap();
        let other = init_remote(remote.parent().unwrap(), "other", format);
        std::fs::rename(other, remote).unwrap();
        let hash = ["hash-object", "-w", "--stdin"];
        let blob = plumbing_in(remote, &hash, Some(manifest.as_bytes()));
        let tree = format!("100644 blob {}\t{MANIFEST}\n", blob.trim());
        let tree = plumbing_in(remote, &["mktree"], Some(tree.as_bytes()));
        let commit = plumbing_in(remote, &["commit-tree", tree.trim(), "-m", "anew"], None);
        self.point_ref(&[DEFAULT_BOARD_REF, commit.trim()]);
    }

    pub(super) fn replace_by_another(&self) -> Option<Oid> {
        let deleted = self.delete();
        let (home, checkout) = (TestDir::new(), &self.setup.checkout);
        let settings = detached_settings(home.path(), checkout, None);
        let request = default_init_req(&self.setup.remote, checkout);
        init_board_by(self.place.transport(), settings, request).unwrap();
        deleted
    }

    /// Answers with every answer that was given on the way.
    fn take(&mut self, step: Step) -> Vec<Answered> {
        match step {
            Step::Append(store) => self.append(store),
            Step::Exchange(store) => return vec![self.exchange_once(store)],
            Step::PullAndExchange(store) => {
                let (pulled, seeded) = self.pulled(store);
                self.append(store);
                return vec![pulled, self.exchange(&self.stores[store], seeded, || {})];
            }
            Step::Pull(store) => return vec![self.pulled(store).0],
            Step::Overtaken(store, by) => {
                self.append(store);
                self.append(by);
                let mut answers = Vec::new();
                let last = self.exchange(&self.stores[store], None, || {
                    if answers.is_empty() {
                        answers.push(self.exchange_once(by));
                    }
                });
                answers.push(last);
                return answers;
            }
            Step::Refused(store) => return vec![self.exchange_meeting(store, Fate::Refused)],
            Step::AnswerLost(store) => {
                return vec![self.exchange_meeting(store, Fate::AnswerLost)];
            }
            Step::LostOnTheWay(store) => {
                return vec![self.exchange_meeting(store, Fate::LostOnTheWay)];
            }
            Step::Unreachable(store) => {
                self.disconnect();
                return vec![self.exchange_once(store)];
            }
            Step::CutOff(store) => {
                let store = &self.stores[store];
                return vec![self.exchange(store, None, || self.disconnect())];
            }
            Step::Rejoin(store) => return self.rejoin(store),
            Step::Rebind(store) => return vec![self.rebind(store)],
            Step::Delete => {
                let deleted = self.delete();
                self.deleted = self.deleted.take().or(deleted);
            }
            Step::ReplacedByAnother => {
                let deleted = self.replace_by_another();
                self.deleted = self.deleted.take().or(deleted);
            }
            Step::ReplacedMeanwhile(store) => {
                self.append(store);
                let mut deleted = None;
                let answered = self.exchange(&self.stores[store], None, || {
                    deleted = deleted.take().or_else(|| self.replace_by_another());
                });
                self.deleted = self.deleted.take().or(deleted);
                return vec![answered];
            }
            Step::Restore => {
                let Some(tip) = self.deleted.take() else {
                    return Vec::new();
                };
                match &self.place {
                    Place::Git(_) => self.point_ref(&[DEFAULT_BOARD_REF, tip.as_str()]),
                    Place::Server(server) => server.server().restore(tip),
                }
            }
            Step::RollBack => self.roll_back(),
        }
        Vec::new()
    }
}

/// The answer of each step, and what the stores and the remote held after it.
fn taken(mut board: Published, steps: &[Step]) -> Vec<(Vec<Answered>, Left)> {
    let take = |step: &Step| (board.take(*step), board.left());
    steps.iter().map(take).collect()
}

pub(super) fn agree_on(steps: &[Step]) -> Left {
    agreed(steps).pop().unwrap().1
}

/// The answers of each step, and what it left.
pub(super) fn agreed(steps: &[Step]) -> Vec<(Vec<Answered>, Left)> {
    let (git, server) = std::thread::scope(|threads| {
        let server = threads.spawn(|| taken(over_a_server(), steps));
        let git = taken(over_git(), steps);
        (git, server.join().unwrap())
    });
    for (at, (over_server, over_git)) in server.iter().zip(&git).enumerate() {
        assert_eq!(over_server, over_git, "after {:?}", &steps[..=at]);
    }
    git
}
