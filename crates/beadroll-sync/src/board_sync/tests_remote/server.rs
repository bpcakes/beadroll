//! A board server in memory that fails as one with storage does, and a store's side of it, which
//! keeps nothing on the store's machine.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;

use beadroll_git::{Deadline, ObjectFormat, ObjectKind, Oid, REGULAR_BLOB, TreeEntry, object_id};
use beadroll_store::{
    BoardStore, Memo, SegmentDigest, board_segment_files, read, repair_board_tail,
};

use super::super::local::local_segments;
use super::super::remote::BoardRemote;
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult};

type Segments = BTreeMap<String, Oid>;
type Contents = BTreeMap<Oid, Vec<u8>>;

struct Version {
    made_from: Option<Oid>,
    segments: Segments,
}

fn name_of_segments(segments: &Segments, format: ObjectFormat) -> Oid {
    let lines: String = (segments.iter())
        .map(|(path, id)| format!("{id} {path}\n"))
        .collect();
    object_id(ObjectKind::Tree, lines.as_bytes(), format)
}

fn name_of_version(segments: &Oid, made_from: &Oid) -> Oid {
    let line = format!("{segments} made from {made_from}");
    object_id(ObjectKind::Commit, line.as_bytes(), made_from.format())
}

/// What becomes of the next replacement that a store sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Fate {
    #[default]
    Judged,
    Refused,
    /// The server crashes after its transaction, or its answer does not arrive.
    AnswerLost,
    /// The server crashes before its transaction, or the request does not arrive.
    LostOnTheWay,
    /// The server is busy or full, and has undone its transaction.
    NotStored,
    /// Another version is published on top of it before the second delivery.
    DeliveredTwice,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Damage {
    Missing,
    Garbled,
}

pub(super) enum Answer {
    Published,
    Moved,
    Refused,
}

#[derive(Clone)]
pub(super) struct Replacement {
    version: Oid,
    segments: Segments,
    /// Only what the replaced version does not hold.
    contents: Contents,
}

pub(super) struct Server {
    format: ObjectFormat,
    published: Option<Oid>,
    versions: BTreeMap<Oid, Version>,
    /// What the published version holds. Older content is cleaned up.
    contents: Contents,
    backups: Contents,
    /// The version that the next answer about the board is read from, though a later one is
    /// published.
    older_copy: Option<Oid>,
    pub(super) fate: Fate,
    pub(super) reachable: bool,
}

/// The four requests that a store makes. Each is one transaction, and no two share one.
impl Server {
    pub(super) fn board(&mut self) -> Option<(Oid, Segments)> {
        let version = self.older_copy.take().or(self.published.clone())?;
        let segments = self.versions[&version].segments.clone();
        Some((version, segments))
    }

    fn content(&self, id: &Oid) -> Option<Vec<u8>> {
        self.contents.get(id).cloned()
    }

    fn includes(&self, version: &Oid, earlier: &Oid) -> bool {
        let made_from = |at: &Oid| self.versions.get(at)?.made_from.clone();
        std::iter::successors(Some(version.clone()), made_from).any(|at| at == *earlier)
    }

    fn replace(&mut self, replaced: &Oid, with: Replacement) -> Answer {
        if self.fate == Fate::Refused {
            return Answer::Refused;
        }
        let published = self.published.clone();
        if published.is_some_and(|published| self.includes(&published, &with.version)) {
            return Answer::Published;
        }
        if self.published.as_ref() != Some(replaced) {
            return Answer::Moved;
        }
        let segments = name_of_segments(&with.segments, self.format);
        assert_eq!(with.version, name_of_version(&segments, replaced));
        for (id, content) in with.contents {
            assert_eq!(object_id(ObjectKind::Blob, &content, self.format), id);
            self.backups.insert(id.clone(), content.clone());
            self.contents.insert(id, content);
        }
        let version = Version {
            made_from: Some(replaced.clone()),
            segments: with.segments,
        };
        self.versions.insert(with.version.clone(), version);
        self.publish(with.version);
        Answer::Published
    }

    fn publish(&mut self, version: Oid) {
        let segments = &self.versions[&version].segments;
        let held = |id: &Oid| self.contents.contains_key(id);
        assert!(segments.values().all(held), "a segment was not sent");
        self.contents
            .retain(|id, _| segments.values().any(|held| held == id));
        self.published = Some(version);
    }
}

/// What happens to a server apart from the requests it answers.
impl Server {
    pub(super) fn with_empty_board(version: Oid) -> Self {
        let empty = Version {
            made_from: None,
            segments: Segments::new(),
        };
        Self {
            format: version.format(),
            published: Some(version.clone()),
            versions: BTreeMap::from([(version, empty)]),
            contents: Contents::new(),
            backups: Contents::new(),
            older_copy: None,
            fate: Fate::Judged,
            reachable: true,
        }
    }

    fn made_from(&self) -> Option<Oid> {
        self.versions[self.published.as_ref()?].made_from.clone()
    }

    pub(super) fn delete(&mut self) -> Option<Oid> {
        self.published.take()
    }

    pub(super) fn restore(&mut self, version: Oid) {
        self.contents = self.backups.clone();
        self.publish(version);
    }

    pub(super) fn roll_back(&mut self) {
        if let Some(earlier) = self.made_from() {
            self.restore(earlier);
        }
    }

    pub(super) fn answer_from_an_older_copy(&mut self) {
        self.older_copy = self.made_from();
    }

    pub(super) fn damage(&mut self, damage: Damage) {
        match damage {
            Damage::Missing => self.contents.clear(),
            Damage::Garbled => (self.contents.values_mut()).for_each(|content| content.reverse()),
        }
    }

    pub(super) fn repair(&mut self) {
        self.restore(self.published.clone().unwrap());
    }

    fn publish_on_top(&mut self) {
        let below = self.published.clone().unwrap();
        let segments = self.versions[&below].segments.clone();
        let version = name_of_version(&name_of_segments(&segments, self.format), &below);
        let on_top = Version {
            made_from: Some(below),
            segments,
        };
        self.versions.insert(version.clone(), on_top);
        self.publish(version);
    }
}

pub(super) struct ServerRemote<'a> {
    server: &'a RefCell<Server>,
    store: &'a BoardStore,
    format: ObjectFormat,
    listed: BTreeMap<Oid, Segments>,
    brought: Contents,
    staged: Segments,
    to_send: Contents,
    memo: Memo,
}

impl<'a> ServerRemote<'a> {
    pub(super) fn new(server: &'a RefCell<Server>, store: &'a BoardStore) -> Self {
        Self {
            server,
            store,
            format: server.borrow().format,
            listed: BTreeMap::new(),
            brought: Contents::new(),
            staged: Segments::new(),
            to_send: Contents::new(),
            memo: Memo::default(),
        }
    }

    /// Every request goes through here, and none may be made under ws.lock.
    fn request(&self) -> RefMut<'_, Server> {
        let unlocked = self.store.lock_ws(Deadline::Never, None).is_ok();
        assert!(unlocked, "a request was made under ws.lock");
        self.server.borrow_mut()
    }

    fn unreachable(&self) -> Error {
        Error::RemoteUnreachable(format!("cannot reach {}", self.shown()))
    }

    fn has_id(&self, content: &[u8], id: &Oid) -> bool {
        object_id(ObjectKind::Blob, content, self.format) == *id
    }

    /// Also what the store has itself, since it may have appended by the time that is asked for.
    fn bring(&mut self, segments: &Segments) -> Result<(), Error> {
        for (path, id) in segments {
            let own = read(&self.store.workspace().dir.join(path)).ok();
            let content = own
                .filter(|content| self.has_id(content, id))
                .or_else(|| self.request().content(id))
                .filter(|content| self.has_id(content, id));
            let Some(content) = content else {
                let shown = self.shown();
                return Err(Error::RemoteDamaged(format!("{shown} lacks {id}")));
            };
            self.brought.insert(id.clone(), content);
        }
        Ok(())
    }
}

impl BoardRemote for ServerRemote<'_> {
    fn current(&mut self) -> Result<Option<Oid>, Error> {
        if !self.request().reachable {
            return Err(self.unreachable());
        }
        loop {
            let Some((version, segments)) = self.request().board() else {
                return Ok(None);
            };
            match self.bring(&segments) {
                Ok(()) => {
                    self.listed.insert(version.clone(), segments);
                    return Ok(Some(version));
                }
                // Unless the board has moved on since, and its older content was cleaned up.
                Err(error) => {
                    let now = self.request().board();
                    if now.is_some_and(|(now, _)| now == version) {
                        return Err(error);
                    }
                }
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
        Ok(self.brought[content].clone())
    }

    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error> {
        Ok(self.request().includes(version, earlier))
    }

    fn stage(&mut self, version: &Oid) -> Result<BoardBuiltTree, Error> {
        let ws = self.store.workspace();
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

    fn commit(&mut self, parent: &Oid, staged: &Oid) -> Result<Oid, Error> {
        Ok(name_of_version(staged, parent))
    }

    fn publish(&mut self, version: &Oid, replaces: Option<&Oid>) -> BoardPushResult {
        let mut server = self.request();
        let replaced = replaces.expect("an exchange replaces what it fetched");
        let lost = |error| BoardPushResult::Uncertain {
            message: "no answer".to_owned(),
            error,
        };
        let with = Replacement {
            version: version.clone(),
            segments: self.staged.clone(),
            contents: self.to_send.clone(),
        };
        match server.fate {
            Fate::LostOnTheWay => return lost(Some(self.unreachable())),
            Fate::NotStored => {
                let full = Error::RemoteUnreachable("the server could not store it".to_owned());
                return BoardPushResult::FailedBeforeStart(full);
            }
            Fate::DeliveredTwice => {
                server.replace(replaced, with.clone());
                server.publish_on_top();
            }
            Fate::Judged | Fate::Refused | Fate::AnswerLost => {}
        }
        match server.replace(replaced, with) {
            Answer::Published if server.fate == Fate::AnswerLost => lost(None),
            Answer::Published => BoardPushResult::Ok,
            Answer::Moved => BoardPushResult::Rejected,
            Answer::Refused => BoardPushResult::Refused {
                message: "not allowed".to_owned(),
            },
        }
    }

    fn memo(&mut self) -> &mut Memo {
        &mut self.memo
    }

    fn shown(&self) -> String {
        "the board server".to_owned()
    }
}
