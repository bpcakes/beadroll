//! The steps that boards take over git and over a server.

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_test_support::git_command;

use super::super::tests_support::remote_tip;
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
                let deleted = match &self.place {
                    Place::Git(remote) => {
                        let tip = remote_tip(remote, DEFAULT_BOARD_REF);
                        self.point_ref(&["-d", DEFAULT_BOARD_REF]);
                        tip
                    }
                    Place::Server(server) => server.server().delete(),
                };
                self.deleted = deleted.or(self.deleted.take());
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
            Step::RollBack => match &self.place {
                Place::Git(remote) => {
                    let earlier = format!("{DEFAULT_BOARD_REF}^");
                    if let Some(earlier) = remote_tip(remote, &earlier) {
                        self.point_ref(&[DEFAULT_BOARD_REF, earlier.as_str()]);
                    }
                }
                Place::Server(server) => server.server().roll_back(),
            },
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
    let (git, server) = std::thread::scope(|threads| {
        let server = threads.spawn(|| taken(over_a_server(), steps));
        let git = taken(over_git(), steps);
        (git, server.join().unwrap())
    });
    for (at, (over_server, over_git)) in server.iter().zip(&git).enumerate() {
        assert_eq!(over_server, over_git, "after {:?}", &steps[..=at]);
    }
    git.into_iter().next_back().unwrap().1
}
