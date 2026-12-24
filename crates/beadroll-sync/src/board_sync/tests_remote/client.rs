//! A store's side of the board server. It keeps nothing on the store's machine.

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{BoardManifest, DEFAULT_BOARD_REF};
use beadroll_core::id::ReplicaId;
use beadroll_core::published::JournalPath;
use beadroll_git::{Deadline, ObjectFormat, ObjectKind, Oid, REGULAR_BLOB, TreeEntry, object_id};
use beadroll_store::{
    BoardStore, BoardTransportLock, Memo, SegmentDigest, Settings, StagedBoardDir, Workspace,
    board_segment_files, hex_token, read, repair_board_tail,
};

use super::super::local::local_segments;
use super::super::remote::{BoardBuiltTree, BoardPushResult, BoardRemote};
use super::super::transport::{
    Address, BoardManifestPolicy, Found, Sought, StagedBoard, Transport, map_board_manifest_error,
};
use super::server::{
    Answer, Contents, Damaged, Fate, Replacement, Segments, Server, name_of_segments,
    name_of_version,
};
use crate::error::Error;
use crate::link::SyncDirection;

/// A server with one board. What a command fetched stays here for as long as the command runs.
pub(super) struct ByServer {
    server: RefCell<Server>,
    brought: RefCell<Contents>,
}

impl ByServer {
    pub(super) fn new(server: Server) -> Self {
        Self {
            server: RefCell::new(server),
            brought: RefCell::new(Contents::new()),
        }
    }

    pub(super) fn server(&self) -> RefMut<'_, Server> {
        self.server.borrow_mut()
    }

    /// Every request goes through here. None may be made under the ws.lock of `store`.
    fn request(&self, store: Option<&BoardStore>) -> Result<RefMut<'_, Server>, Error> {
        let locked = |store: &BoardStore| store.lock_ws(Deadline::Never, None).is_err();
        assert!(
            !store.is_some_and(locked),
            "a request was made under ws.lock"
        );
        let mut server = self.server();
        match &mut server.requests_left {
            Some(0) => return Err(unreachable()),
            Some(left) => *left -= 1,
            None => {}
        }
        Ok(server)
    }
}

const SHOWN: &str = "the board server";

fn unreachable() -> Error {
    Error::RemoteUnreachable(format!("cannot reach {SHOWN}"))
}

impl Transport for ByServer {
    fn find(
        &self,
        _settings: &Settings,
        _staged: &StagedBoardDir,
        address: &Address<'_>,
        sought: Sought,
    ) -> Result<Found, Error> {
        let server = self.request(None)?;
        let ref_name = address.ref_name;
        assert_eq!(ref_name, DEFAULT_BOARD_REF, "the server has one board");
        match (sought, &server.published) {
            (Sought::Board | Sought::BoundBoard(_), None) => {
                let missing = format!("{ref_name} does not exist on {SHOWN}");
                return Err(Error::ManifestMissing(missing));
            }
            (Sought::Vacancy(_), Some(_)) => {
                let taken = format!("{ref_name} already exists on {SHOWN}");
                return Err(Error::Validation(taken));
            }
            (Sought::Vacancy(Some(asked)), None) if asked != server.format => {
                let other = format!("{SHOWN} uses {} object format, not {asked}", server.format);
                return Err(Error::Store(beadroll_store::Error::Config(other)));
            }
            (Sought::Board | Sought::BoundBoard(_), Some(_)) | (Sought::Vacancy(_), None) => {}
        }
        Ok(Found {
            remote: address.remote.to_owned(),
            endpoint: address.remote.to_owned(),
            object_format: server.format,
        })
    }

    fn open_staged<'a>(
        &'a self,
        spec: StagedBoard<'a>,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error> {
        assert_eq!(spec.object_format, self.server().format);
        Ok(Box::new(ServerRemote::new(
            self,
            spec.ws,
            None,
            spec.policy,
        )))
    }

    fn open<'a>(
        &'a self,
        transport_lock: &'a BoardTransportLock<'a>,
        _direction: SyncDirection,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error> {
        let store = transport_lock.store();
        let policy = BoardManifestPolicy::of(transport_lock.binding());
        let remote = ServerRemote::new(self, store.workspace(), Some(store), policy);
        Ok(Box::new(remote))
    }
}

struct ServerRemote<'a> {
    by: &'a ByServer,
    ws: &'a Workspace,
    /// None as long as the store is only being set up.
    store: Option<&'a BoardStore>,
    policy: BoardManifestPolicy,
    format: ObjectFormat,
    listed: BTreeMap<Oid, Segments>,
    manifest: Option<BoardManifest>,
    staged: Segments,
    to_send: Contents,
    to_make: Option<BoardManifest>,
    attempt: String,
    memo: Memo,
}

impl<'a> ServerRemote<'a> {
    fn new(
        by: &'a ByServer,
        ws: &'a Workspace,
        store: Option<&'a BoardStore>,
        policy: BoardManifestPolicy,
    ) -> Self {
        Self {
            by,
            ws,
            store,
            policy,
            format: by.server().format,
            listed: BTreeMap::new(),
            manifest: None,
            staged: Segments::new(),
            to_send: Contents::new(),
            to_make: None,
            attempt: String::new(),
            memo: Memo::default(),
        }
    }

    fn request(&self) -> Result<RefMut<'_, Server>, Error> {
        self.by.request(self.store)
    }

    fn damaged(&self) -> Error {
        Error::RemoteDamaged(format!("{SHOWN} has lost some content"))
    }

    fn has_id(&self, content: &[u8], id: &Oid) -> bool {
        object_id(ObjectKind::Blob, content, self.format) == *id
    }

    /// Also what the store has itself, since it may have appended by the time that is asked for.
    fn bring(&mut self, segments: &Segments) -> Result<(), Error> {
        for (path, id) in segments {
            let own = read(&self.ws.dir.join(path)).ok();
            let content = match own.filter(|content| self.has_id(content, id)) {
                Some(content) => Some(content),
                None => self.request()?.content(id),
            };
            let checked = content.filter(|content| self.has_id(content, id));
            let content = checked.ok_or_else(|| self.damaged())?;
            self.by.brought.borrow_mut().insert(id.clone(), content);
        }
        Ok(())
    }
}

impl BoardRemote for ServerRemote<'_> {
    fn current(&mut self) -> Result<Option<Oid>, Error> {
        loop {
            let answered = self.request()?.board();
            let answered = answered.map_err(|Damaged| self.damaged())?;
            let Some((version, manifest, segments)) = answered else {
                return Ok(None);
            };
            let checked = self.policy.check(&manifest);
            checked.map_err(|error| map_board_manifest_error(error, "the board", SHOWN))?;
            let brought = self.bring(&segments);
            // An older version came from a copy, or was replaced since. Its content may be gone.
            if self.request()?.is_published(&version) {
                brought?;
                self.listed.insert(version.clone(), segments);
                self.manifest = Some(manifest);
                return Ok(Some(version));
            }
        }
    }

    fn listing(&mut self, version: &Oid) -> Result<Vec<TreeEntry>, Error> {
        let entry = |(path, oid): (&String, &Oid)| TreeEntry {
            mode: REGULAR_BLOB,
            path: path.clone().into_bytes(),
            oid: oid.clone(),
        };
        Ok(self.listed[version].iter().map(entry).collect())
    }

    fn segment(&mut self, _version: &Oid, content: &Oid) -> Result<Vec<u8>, Error> {
        Ok(self.by.brought.borrow()[content].clone())
    }

    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error> {
        Ok(self.request()?.includes(version, earlier))
    }

    fn manifest(&mut self) -> Result<BoardManifest, Error> {
        Ok(self.manifest.clone().expect("asked for after a fetch"))
    }

    fn replicas(&mut self) -> BTreeSet<ReplicaId> {
        let paths = self.listed.values().flat_map(BTreeMap::keys);
        (paths.filter_map(|path| JournalPath::canonical(path)))
            .map(|parsed| parsed.replica)
            .collect()
    }

    fn stage_empty(&mut self, manifest: &BoardManifest) -> Result<Oid, Error> {
        self.to_make = Some(manifest.clone());
        Ok(name_of_segments(&self.staged, self.format))
    }

    fn stage(&mut self, version: &Oid) -> Result<BoardBuiltTree, Error> {
        let ws = self.ws;
        for path in board_segment_files(ws)? {
            repair_board_tail(&path, &ws.settings.clock, &ws.settings.failpoints)?;
        }
        let local = local_segments(ws, &mut self.memo, self.format)?;
        let published = &self.listed[version];
        self.staged.clear();
        self.to_send.clear();
        for (path, (id, _)) in &local {
            if published.get(path) != Some(id) {
                self.to_send.insert(id.clone(), read(&ws.dir.join(path))?);
            }
            self.staged.insert(path.clone(), id.clone());
        }
        if self.staged == *published {
            return Ok(BoardBuiltTree::Unchanged);
        }
        let digest = |(path, (oid, len))| (path, SegmentDigest { len, oid });
        Ok(BoardBuiltTree::Changed {
            tree: name_of_segments(&self.staged, self.format),
            digests: local.into_iter().map(digest).collect(),
        })
    }

    fn commit(&mut self, parent: Option<&Oid>, staged: &Oid) -> Result<Oid, Error> {
        self.attempt = hex_token(12);
        let version = name_of_version(staged, parent, &self.attempt);
        let meant = (parent.cloned(), self.staged.clone());
        (self.by.server().named).insert(version.clone(), meant);
        Ok(version)
    }

    fn publish(&mut self, version: &Oid, replaces: Option<&Oid>) -> BoardPushResult {
        let lost = |error| BoardPushResult::Uncertain {
            message: "no answer".to_owned(),
            error,
        };
        let mut server = match self.request() {
            Ok(server) => server,
            Err(error) => return lost(Some(error)),
        };
        let with = Replacement {
            version: version.clone(),
            attempt: self.attempt.clone(),
            manifest: self.to_make.clone(),
            segments: self.staged.clone(),
            contents: self.to_send.clone(),
        };
        match server.fate {
            Fate::LostOnTheWay => {
                server.held_up = Some((replaces.cloned(), with));
                return lost(Some(unreachable()));
            }
            Fate::NotStored => {
                let full = Error::RemoteUnreachable("the server could not store it".to_owned());
                return BoardPushResult::FailedBeforeStart(full);
            }
            Fate::DeliveredTwice => {
                if matches!(server.replace(replaces, with.clone()), Answer::Published) {
                    server.publish_on_top();
                }
            }
            Fate::Judged | Fate::Refused | Fate::AnswerLost => {}
        }
        match server.replace(replaces, with) {
            _ if server.fate == Fate::AnswerLost => lost(None),
            Answer::Published => BoardPushResult::Ok,
            Answer::Moved => BoardPushResult::Rejected,
            Answer::Refused => BoardPushResult::Refused {
                message: "not allowed".to_owned(),
            },
            // It may have been stored by an earlier delivery.
            Answer::Damaged => lost(Some(self.damaged())),
        }
    }

    fn memo(&mut self) -> &mut Memo {
        &mut self.memo
    }

    fn shown(&self) -> String {
        SHOWN.to_owned()
    }
}
