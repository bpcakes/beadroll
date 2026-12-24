//! A board server in memory that fails as one with storage does, and a store's side of it, which
//! keeps nothing on the store's machine.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;

use beadroll_git::{Deadline, ObjectFormat, ObjectKind, Oid, REGULAR_BLOB, TreeEntry, object_id};
use beadroll_store::{
    BoardStore, Memo, SegmentDigest, board_segment_files, hex_token, read, repair_board_tail,
};

use super::super::local::local_segments;
use super::super::remote::BoardRemote;
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult};

pub(super) type Segments = BTreeMap<String, Oid>;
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

fn name_of_version(segments: &Oid, made_from: &Oid, attempt: &str) -> Oid {
    let line = format!("{segments} made from {made_from} by {attempt}");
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
    /// The server crashes before its transaction, or the request does not arrive in time.
    LostOnTheWay,
    /// The server is busy or full, and has undone its transaction.
    NotStored,
    /// Another version is published on top of it before the second delivery.
    DeliveredTwice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Damage {
    Missing,
    Garbled,
    /// The server holds what it should, and something else arrives.
    OnTheWay,
}

/// The server does not hold what the published version is made of.
pub(super) struct Damaged;

pub(super) enum Answer {
    Published,
    Moved,
    Refused,
    Damaged,
}

#[derive(Clone)]
pub(super) struct Replacement {
    version: Oid,
    /// The same whenever this replacement is delivered, and in no other.
    attempt: String,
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
    garbles: bool,
    /// What the stores have named. A server only learns that with a replacement, but tests ask.
    named: BTreeMap<Oid, (Oid, Segments)>,
    /// A replacement that its store has given up on.
    held_up: Option<(Oid, Replacement)>,
    pub(super) fate: Fate,
    /// How many more requests it answers, if it is about to become unreachable.
    requests_left: Option<usize>,
}

/// The requests that a store makes. Each is one transaction, and no two share one.
impl Server {
    fn board(&mut self) -> Result<Option<(Oid, Segments)>, Damaged> {
        let Some(version) = self.older_copy.take().or(self.published.clone()) else {
            return Ok(None);
        };
        self.check_contents()?;
        let segments = self.versions[&version].segments.clone();
        Ok(Some((version, segments)))
    }

    /// Unlike the others, never answered by a copy.
    fn is_published(&self, version: &Oid) -> bool {
        self.published.as_ref() == Some(version)
    }

    fn content(&self, id: &Oid) -> Option<Vec<u8>> {
        let mut content = self.contents.get(id).cloned()?;
        if self.garbles {
            content.reverse();
        }
        Some(content)
    }

    fn includes(&self, version: &Oid, earlier: &Oid) -> bool {
        self.versions_up_to(Some(version)).any(|at| at == *earlier)
    }

    fn replace(&mut self, replaced: &Oid, with: Replacement) -> Answer {
        if self.fate == Fate::Refused {
            return Answer::Refused;
        }
        if self.check_contents().is_err() {
            return Answer::Damaged;
        }
        if self.still_includes(&with.version) {
            return Answer::Published;
        }
        if self.published.as_ref() != Some(replaced) {
            return Answer::Moved;
        }
        let segments = name_of_segments(&with.segments, self.format);
        let named = name_of_version(&segments, replaced, &with.attempt);
        assert_eq!(with.version, named);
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

impl Server {
    fn versions_up_to(&self, last: Option<&Oid>) -> impl Iterator<Item = Oid> {
        let made_from = |at: &Oid| self.versions.get(at)?.made_from.clone();
        std::iter::successors(last.cloned(), made_from)
    }

    /// The published version and all that led to it.
    pub(super) fn versions(&self) -> impl Iterator<Item = Oid> {
        self.versions_up_to(self.published.as_ref())
    }

    /// Whatever a store has itself, what the server has lost is not published any more.
    fn check_contents(&self) -> Result<(), Damaged> {
        let Some(segments) = self.segments() else {
            return Ok(());
        };
        let held = |id: &Oid| {
            let content = self.contents.get(id);
            content.is_some_and(|content| object_id(ObjectKind::Blob, content, self.format) == *id)
        };
        segments.values().all(held).then_some(()).ok_or(Damaged)
    }

    /// The segments of the published version.
    pub(super) fn segments(&self) -> Option<&Segments> {
        Some(self.segments_of(self.published.as_ref()?))
    }

    pub(super) fn segments_of(&self, version: &Oid) -> &Segments {
        &self.versions[version].segments
    }

    pub(super) fn still_includes(&self, version: &Oid) -> bool {
        let published = self.published.as_ref();
        published.is_some_and(|published| self.includes(published, version))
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
            garbles: false,
            held_up: None,
            named: BTreeMap::new(),
            fate: Fate::Judged,
            requests_left: None,
        }
    }

    /// Which version a store meant to replace with the one it named, and by what.
    pub(super) fn named(&self, version: &Oid) -> &(Oid, Segments) {
        &self.named[version]
    }

    pub(super) fn cut_off_after(&mut self, requests: usize) {
        self.requests_left = Some(requests);
    }

    pub(super) fn reconnect(&mut self) {
        self.requests_left = None;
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
            Damage::OnTheWay => self.garbles = true,
        }
    }

    pub(super) fn repair(&mut self) {
        self.garbles = false;
        self.restore(self.published.clone().unwrap());
    }

    pub(super) fn let_the_held_up_arrive(&mut self) {
        let (replaced, with) = self.held_up.take().unwrap();
        self.replace(&replaced, with);
    }

    fn publish_on_top(&mut self) {
        let below = self.published.clone().unwrap();
        let segments = self.versions[&below].segments.clone();
        let holding = name_of_segments(&segments, self.format);
        let version = name_of_version(&holding, &below, &hex_token(12));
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
    attempt: String,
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
            attempt: String::new(),
            memo: Memo::default(),
        }
    }

    /// Every request goes through here, and none may be made under ws.lock.
    fn request(&self) -> Result<RefMut<'_, Server>, Error> {
        let unlocked = self.store.lock_ws(Deadline::Never, None).is_ok();
        assert!(unlocked, "a request was made under ws.lock");
        let mut server = self.server.borrow_mut();
        match &mut server.requests_left {
            Some(0) => return Err(self.unreachable()),
            Some(left) => *left -= 1,
            None => {}
        }
        Ok(server)
    }

    fn unreachable(&self) -> Error {
        Error::RemoteUnreachable(format!("cannot reach {}", self.shown()))
    }

    fn damaged(&self) -> Error {
        Error::RemoteDamaged(format!("{} has lost some content", self.shown()))
    }

    fn has_id(&self, content: &[u8], id: &Oid) -> bool {
        object_id(ObjectKind::Blob, content, self.format) == *id
    }

    /// Also what the store has itself, since it may have appended by the time that is asked for.
    fn bring(&mut self, segments: &Segments) -> Result<(), Error> {
        for (path, id) in segments {
            let own = read(&self.store.workspace().dir.join(path)).ok();
            let content = match own.filter(|content| self.has_id(content, id)) {
                Some(content) => Some(content),
                None => self.request()?.content(id),
            };
            let checked = content.filter(|content| self.has_id(content, id));
            let content = checked.ok_or_else(|| self.damaged())?;
            self.brought.insert(id.clone(), content);
        }
        Ok(())
    }
}

impl BoardRemote for ServerRemote<'_> {
    fn current(&mut self) -> Result<Option<Oid>, Error> {
        loop {
            let answered = self.request()?.board();
            let Some((version, segments)) = answered.map_err(|Damaged| self.damaged())? else {
                return Ok(None);
            };
            let brought = self.bring(&segments);
            // An older version came from a copy, or was replaced since. Its content may be gone.
            if self.request()?.is_published(&version) {
                brought?;
                self.listed.insert(version.clone(), segments);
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
        Ok(self.brought[content].clone())
    }

    fn includes(&mut self, version: &Oid, earlier: &Oid) -> Result<bool, Error> {
        Ok(self.request()?.includes(version, earlier))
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
        self.attempt = hex_token(12);
        let version = name_of_version(staged, parent, &self.attempt);
        let meant = (parent.clone(), self.staged.clone());
        (self.server.borrow_mut().named).insert(version.clone(), meant);
        Ok(version)
    }

    fn publish(&mut self, version: &Oid, replaces: Option<&Oid>) -> BoardPushResult {
        let replaced = replaces.expect("an exchange replaces what it fetched");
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
            segments: self.staged.clone(),
            contents: self.to_send.clone(),
        };
        match server.fate {
            Fate::LostOnTheWay => {
                server.held_up = Some((replaced.clone(), with));
                return lost(Some(self.unreachable()));
            }
            Fate::NotStored => {
                let full = Error::RemoteUnreachable("the server could not store it".to_owned());
                return BoardPushResult::FailedBeforeStart(full);
            }
            Fate::DeliveredTwice => {
                if matches!(server.replace(replaced, with.clone()), Answer::Published) {
                    server.publish_on_top();
                }
            }
            Fate::Judged | Fate::Refused | Fate::AnswerLost => {}
        }
        match server.replace(replaced, with) {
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
        "the board server".to_owned()
    }
}
