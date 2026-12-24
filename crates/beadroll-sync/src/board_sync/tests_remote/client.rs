//! A store's side of the board server. It keeps nothing on the store's machine.

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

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

/// A server with one board.
pub(super) struct ByServer {
    server: RefCell<Server>,
    /// The version that each store fetched last, with its content.
    brought: RefCell<BTreeMap<PathBuf, (Oid, Contents)>>,
}

impl ByServer {
    pub(super) fn new(server: Server) -> Self {
        Self {
            server: RefCell::new(server),
            brought: RefCell::default(),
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

fn other_ids(uses: ObjectFormat, asked: ObjectFormat) -> Error {
    let other = format!("{SHOWN} uses {uses} object format, not {asked}");
    Error::Store(beadroll_store::Error::Config(other))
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
                return Err(other_ids(server.format, asked));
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
        let (ws, format) = (spec.ws, spec.object_format);
        let remote = ServerRemote::new(self, ws, None, spec.policy, format);
        Ok(Box::new(remote))
    }

    fn open<'a>(
        &'a self,
        transport_lock: &'a BoardTransportLock<'a>,
        _direction: SyncDirection,
    ) -> Result<Box<dyn BoardRemote + 'a>, Error> {
        let store = transport_lock.store();
        let binding = transport_lock.binding();
        let (ws, policy) = (store.workspace(), BoardManifestPolicy::of(binding));
        let remote = ServerRemote::new(self, ws, Some(store), policy, binding.object_format);
        Ok(Box::new(remote))
    }
}

struct ServerRemote<'a> {
    by: &'a ByServer,
    ws: &'a Workspace,
    /// None as long as the store is only being set up.
    store: Option<&'a BoardStore>,
    policy: BoardManifestPolicy,
    /// Of the ids that the store has, whatever the server uses by now.
    format: ObjectFormat,
    uses_other_ids: bool,
    fetched: BTreeMap<Oid, Segments>,
    listed: Option<Oid>,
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
        format: ObjectFormat,
    ) -> Self {
        Self {
            by,
            ws,
            store,
            policy,
            format,
            uses_other_ids: false,
            fetched: BTreeMap::new(),
            listed: None,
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
    fn bring(&self, segments: &Segments) -> Result<Contents, Error> {
        let mut brought = Contents::new();
        for (path, id) in segments {
            let own = read(&self.ws.dir.join(path)).ok();
            let content = match own.filter(|content| self.has_id(content, id)) {
                Some(content) => Some(content),
                None => self.request()?.content(id),
            };
            let checked = content.filter(|content| self.has_id(content, id));
            let content = checked.ok_or_else(|| self.damaged())?;
            brought.insert(id.clone(), content);
        }
        Ok(brought)
    }

    fn check(&self, manifest: &BoardManifest, segments: &Segments) -> Result<Contents, Error> {
        let checked = self.policy.check(manifest);
        checked.map_err(|error| map_board_manifest_error(error, "the board", SHOWN))?;
        self.bring(segments)
    }
}

impl BoardRemote for ServerRemote<'_> {
    fn current(&mut self) -> Result<Option<Oid>, Error> {
        self.uses_other_ids = false;
        loop {
            let answered = self.request()?.board();
            let checked = answered
                .as_ref()
                .map(|(_, manifest, segments)| self.check(manifest, segments));
            let version = answered.as_ref().map(|(version, ..)| version);
            // The answer may be from a copy that lags behind, or was replaced since. Whatever was
            // found wrong with it does not count until the server itself confirms the version.
            let server = self.request()?;
            if !server.is_published(version) {
                continue;
            }
            let (format, held) = (server.format, server.check_contents());
            drop(server);
            self.uses_other_ids = format != self.format;
            if self.uses_other_ids {
                return Err(other_ids(format, self.format));
            }
            held.map_err(|Damaged| self.damaged())?;
            let Some((version, manifest, segments)) = answered else {
                return Ok(None);
            };
            let brought = (version.clone(), checked.transpose()?.unwrap_or_default());
            (self.by.brought.borrow_mut()).insert(self.ws.dir.clone(), brought);
            self.fetched.insert(version.clone(), segments);
            self.manifest = Some(manifest);
            return Ok(Some(version));
        }
    }

    fn listing(&mut self, version: &Oid) -> Result<Vec<TreeEntry>, Error> {
        let entry = |(path, oid): (&String, &Oid)| TreeEntry {
            mode: REGULAR_BLOB,
            path: path.clone().into_bytes(),
            oid: oid.clone(),
        };
        self.listed = Some(version.clone());
        Ok(self.fetched[version].iter().map(entry).collect())
    }

    fn segment(&mut self, version: &Oid, content: &Oid) -> Result<Vec<u8>, Error> {
        let brought = self.by.brought.borrow();
        let (fetched, contents) = &brought[&self.ws.dir];
        assert_eq!(
            fetched, version,
            "the store has fetched another version since"
        );
        Ok(contents[content].clone())
    }

    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error> {
        Ok(self.request()?.includes(version, earlier))
    }

    fn manifest(&mut self) -> Result<BoardManifest, Error> {
        Ok(self.manifest.clone().expect("asked for after a fetch"))
    }

    fn replicas(&mut self) -> BTreeSet<ReplicaId> {
        let listed = self.listed.iter().map(|version| &self.fetched[version]);
        let paths = listed.flat_map(BTreeMap::keys);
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
        let published = &self.fetched[version];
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
        if server.format != self.format {
            return lost(None);
        }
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

    fn found_another_board(&mut self) -> bool {
        std::mem::take(&mut self.uses_other_ids)
    }
}
