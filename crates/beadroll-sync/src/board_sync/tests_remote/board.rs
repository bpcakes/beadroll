//! A board that three stores publish, over git or over a server, and what the two leave behind.

use std::cell::RefMut;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::board::ActorMeta;
use beadroll_core::code::Code;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{BoardBinding, BoardStore, ForceMode, ForgetTarget, Settings, forget_board};
use beadroll_test_support::executable;

use super::super::exchange::exchange_board_by;
use super::super::init::init_board_by;
use super::super::join::join_board_by;
use super::super::on_store::LockWait;
use super::super::pull::pull_board_by;
use super::super::rebind::rebind_board_by;
use super::super::tests_support::{
    BoardSetup, TestDir, append_line, default_init_req, default_join_req, detached_settings,
    open_op,
};
use super::super::transport::Transport;
use super::super::*;
use super::client::ByServer;
use super::left::{Journals, own_segment};
use super::server::{Fate, Server};
use crate::board_tx::rekey::rekey_board_by;
use crate::board_tx::{BoardRekeyOutcome, BoardWriteMode, emit_board_event};
use crate::link::Git;

pub(super) const STORES: usize = 3;

pub(super) enum Place {
    Git(PathBuf),
    Server(Box<ByServer>),
}

impl Place {
    pub(super) fn transport(&self) -> &dyn Transport {
        match self {
            Self::Git(_) => &Git,
            Self::Server(server) => server.as_ref(),
        }
    }
}

pub(super) struct Published {
    pub(super) place: Place,
    pub(super) stores: Vec<BoardStore>,
    pub(super) setup: BoardSetup,
    /// The name of the store of each replica there has been.
    pub(super) replicas: Vec<(ReplicaId, String)>,
    pub(super) deleted: Option<Oid>,
    /// All that the stores have ever appended, kept apart from them.
    pub(super) appended: Journals,
    events: usize,
    dir: TestDir,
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
    Made,
    Joined {
        pulled: i64,
        reattached: bool,
        warnings: Vec<String>,
    },
    Rebound(u64),
}

impl Answered {
    pub(super) fn refused(error: &Error) -> Self {
        Self::Failed {
            code: error.code(),
            publication: None,
            told: None,
        }
    }
}

impl Published {
    /// A board that no store has made yet.
    fn nowhere(server: Option<Server>) -> Self {
        let dir = TestDir::new();
        let setup = dir.tx_board_setup("home-0");
        let place = match server {
            Some(server) => Place::Server(Box::new(ByServer::new(server))),
            None => Place::Git(setup.remote.clone()),
        };
        Self {
            place,
            stores: Vec::new(),
            setup,
            replicas: Vec::new(),
            deleted: None,
            appended: Journals::new(),
            events: 0,
            dir,
        }
    }

    fn with_stores(mut self) -> Self {
        assert_eq!(self.make(0), Answered::Made);
        for store in 1..STORES {
            assert!(matches!(self.join(store), Answered::Joined { .. }));
        }
        self
    }

    /// The home and the settings of one store.
    fn settings(&self, store: usize, failpoints: Option<&str>) -> Arc<Settings> {
        let home = self.dir.path().join(format!("home-{store}"));
        detached_settings(&home, &self.setup.checkout, failpoints)
    }

    fn installed(&mut self, at: usize, store: BoardStore) {
        let had = self
            .replicas
            .iter()
            .filter(|(_, name)| name.starts_with(&at.to_string()));
        let name = match had.count() {
            0 => at.to_string(),
            had => format!("{at}+{had}"),
        };
        self.replicas.push((store.initial_binding().replica, name));
        match self.stores.get_mut(at) {
            Some(before) => *before = store,
            None => self.stores.push(store),
        }
    }

    pub(super) fn make(&mut self, store: usize) -> Answered {
        self.make_with(store, None, None)
    }

    pub(super) fn make_in(&mut self, store: usize, format: ObjectFormat) -> Answered {
        self.make_with(store, Some(format), None)
    }

    /// Makes a board, but does not hear that it is there.
    pub(super) fn make_unheard(&mut self, store: usize) -> Answered {
        if let Place::Server(server) = &self.place {
            server.server().fate = Fate::AnswerLost;
        }
        let answered = self.make_with(store, None, Some("push.reply=fail-reply"));
        if let Place::Server(server) = &self.place {
            server.server().fate = Fate::Judged;
        }
        answered
    }

    fn make_with(
        &mut self,
        store: usize,
        object_format: Option<ObjectFormat>,
        failpoints: Option<&str>,
    ) -> Answered {
        let request = BoardInitRequest {
            object_format,
            ..default_init_req(&self.setup.remote, &self.setup.checkout)
        };
        let settings = self.settings(store, failpoints);
        match init_board_by(self.place.transport(), settings, request) {
            Ok(made) => {
                assert!(self.still_includes(&made.tip));
                assert_eq!(&made.binding, made.store.initial_binding());
                self.installed(store, *made.store);
                Answered::Made
            }
            Err(error) => Answered::refused(&error),
        }
    }

    pub(super) fn join(&mut self, store: usize) -> Answered {
        let request = default_join_req(&self.setup.remote, &self.setup.checkout);
        let settings = self.settings(store, None);
        match join_board_by(self.place.transport(), settings, request) {
            Ok(joined) => {
                assert!(self.still_includes(&joined.tip));
                assert_eq!(&joined.binding, joined.store.initial_binding());
                self.installed(store, *joined.store);
                Answered::Joined {
                    pulled: joined.pulled,
                    reattached: joined.reattached,
                    warnings: joined.warnings,
                }
            }
            Err(error) => Answered::refused(&error),
        }
    }

    /// Forgets a store if that is safe, and joins the board with a new one.
    pub(super) fn rejoin(&mut self, store: usize) -> Vec<Answered> {
        let (settings, never) = (self.settings(store, None), Deadline::Never);
        let target = ForgetTarget::Alias("company");
        if let Err(error) = forget_board(&settings, target, ForceMode::Safe, never, None) {
            return vec![Answered::refused(&error.into())];
        }
        vec![self.join(store)]
    }

    /// Binds a store anew to where the board already is, which forgets what is on record.
    pub(super) fn rebind(&mut self, store: usize) -> Answered {
        let request = BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: self.setup.remote.to_str().unwrap().to_owned(),
            caller_cwd: self.setup.checkout.clone(),
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Force,
            lock_deadline: Deadline::Never,
        };
        let settings = self.settings(store, None);
        match rebind_board_by(self.place.transport(), Arc::clone(&settings), request) {
            Ok(bound) => {
                assert!(self.still_includes(&bound.tip));
                let again = BoardStore::open_alias(settings, "company").unwrap();
                assert_eq!(&bound.binding, again.initial_binding());
                self.stores[store] = again;
                Answered::Rebound(bound.binding.binding_epoch)
            }
            Err(error) => Answered::refused(&error),
        }
    }

    /// An event that a board understands, which `left` does not follow.
    pub(super) fn post(&self, store: usize, body: &str) {
        let (actor, mode) = (ActorMeta::named("alice"), BoardWriteMode::Offline);
        let post = |_: &_, _: &_| Ok((open_op("ops", body), ()));
        emit_board_event(&self.stores[store], &actor, mode, Deadline::Never, post).unwrap();
    }

    pub(super) fn rekey(&mut self, store: usize) -> Result<BoardRekeyOutcome, Error> {
        let (by, never) = (self.place.transport(), Deadline::Never);
        let rekeyed = rekey_board_by(by, &self.stores[store], ForceMode::Safe, never)?;
        let again = BoardStore::open_alias(self.settings(store, None), "company").unwrap();
        assert_eq!(&rekeyed.binding, again.initial_binding());
        self.installed(store, again);
        Ok(rekeyed)
    }

    /// By the names of their stores, as `store` is told before and after what happens meanwhile.
    pub(super) fn replicas_taken(&self, store: usize, meanwhile: impl Fn()) -> [Vec<String>; 2] {
        let store = &self.stores[store];
        let lock = store.lock_transport(Deadline::Never, None).unwrap();
        let direction = SyncDirection::PullOnly;
        let mut remote = self.place.transport().open(&lock, direction).unwrap();
        remote.ready().unwrap();
        let mut told = || -> Vec<String> {
            let version = remote.current().unwrap().unwrap();
            remote.listing(&version).unwrap();
            let taken = remote.replicas().into_iter();
            let mut names: Vec<_> = taken.map(|taken| self.named(taken.as_str())).collect();
            names.sort();
            names
        };
        let before = told();
        meanwhile();
        [before, told()]
    }

    /// How many lines each store has in each of its segments.
    pub(super) fn lines(&self) -> Vec<BTreeMap<String, usize>> {
        let lines = |store| -> BTreeMap<String, usize> {
            let journals = self.on_disk(store).journals.into_iter();
            journals
                .map(|(path, text)| (path, text.lines().count()))
                .collect()
        };
        self.stores.iter().map(lines).collect()
    }

    pub(super) fn append(&mut self, store: usize) {
        self.events += 1;
        let line = format!(r#"{{"v":2,"id":"{}-by-{store}"}}"#, self.events);
        append_line(&self.stores[store], &line);
        let own = self.named(&own_segment(&self.stores[store]));
        let own = self.appended.entry(own).or_default();
        *own = format!("{own}{line}\n");
    }

    pub(super) fn disconnect(&self) {
        match &self.place {
            Place::Git(remote) => {
                std::fs::write(remote.join("packed-refs"), "not a list of refs\n").unwrap();
            }
            Place::Server(server) => server.server().cut_off_after(0),
        }
    }

    fn reconnect(&self) {
        match &self.place {
            Place::Git(remote) => drop(std::fs::remove_file(remote.join("packed-refs"))),
            Place::Server(server) => server.server().reconnect(),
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
        let (by, never) = (self.place.transport(), Deadline::Never);
        let ended = exchange_board_by(by, store, validator, seeded, never, observe);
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
            Place::Server(server) => server.server(),
        }
    }

    pub(super) fn pull(&self, store: &BoardStore) -> Result<BoardPullOutcome<()>, Error> {
        let waits = LockWait::Until(Deadline::Never);
        pull_board_by(
            self.place.transport(),
            store,
            &mut NoopBoardValidator,
            waits,
        )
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
            Err(error) => (Answered::refused(&error), None),
        }
    }

    /// An exchange whose publication meets `fate`.
    pub(super) fn exchange_meeting(&self, store: usize, fate: Fate) -> Answered {
        let remote = match &self.place {
            Place::Git(remote) => remote,
            Place::Server(server) => {
                server.server().fate = fate;
                let answered = self.exchange_once(store);
                server.server().fate = Fate::Judged;
                return answered;
            }
        };
        let failpoints = match fate {
            Fate::AnswerLost => Some("push.reply=fail-reply"),
            Fate::LostOnTheWay => Some("publish.result=error(REMOTE_UNREACHABLE)"),
            Fate::Judged | Fate::Refused | Fate::NotStored | Fate::DeliveredTwice => None,
        };
        let settings = self.settings(store, failpoints);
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
}

pub(super) fn nowhere_on_git() -> Published {
    Published::nowhere(None)
}

pub(super) fn nowhere_on_a_server() -> Published {
    Published::nowhere(Some(Server::without_a_board(ObjectFormat::Sha1)))
}

pub(super) fn over_git() -> Published {
    nowhere_on_git().with_stores()
}

pub(super) fn over_a_server() -> Published {
    nowhere_on_a_server().with_stores()
}
