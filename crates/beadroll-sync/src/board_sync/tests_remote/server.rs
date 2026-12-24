//! A board server in memory that fails as one with storage does.

use std::collections::BTreeMap;

use beadroll_core::board::BoardManifest;
use beadroll_git::{ObjectFormat, ObjectKind, Oid, object_id};
use beadroll_store::hex_token;

pub(super) type Segments = BTreeMap<String, Oid>;
pub(super) type Contents = BTreeMap<Oid, Vec<u8>>;

#[derive(Clone)]
struct Version {
    made_from: Option<Oid>,
    manifest: BoardManifest,
    segments: Segments,
}

pub(super) fn name_of_segments(segments: &Segments, format: ObjectFormat) -> Oid {
    let lines: String = (segments.iter())
        .map(|(path, id)| format!("{id} {path}\n"))
        .collect();
    object_id(ObjectKind::Tree, lines.as_bytes(), format)
}

pub(super) fn name_of_version(segments: &Oid, made_from: Option<&Oid>, attempt: &str) -> Oid {
    let line = format!("{segments} made from {made_from:?} by {attempt}");
    object_id(ObjectKind::Commit, line.as_bytes(), segments.format())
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
    pub(super) version: Oid,
    /// The same whenever this replacement is delivered, and in no other.
    pub(super) attempt: String,
    /// Only of a first version, which makes the board. Later ones keep that of the replaced one.
    pub(super) manifest: Option<BoardManifest>,
    pub(super) segments: Segments,
    /// Only what the replaced version does not hold.
    pub(super) contents: Contents,
}

pub(super) struct Server {
    pub(super) format: ObjectFormat,
    pub(super) published: Option<Oid>,
    versions: BTreeMap<Oid, Version>,
    /// What the published version holds. Older content is cleaned up.
    contents: Contents,
    backups: Contents,
    /// What the next answer about the board is read from, though something else is published. A
    /// copy from before the board was made holds none.
    older_copy: Option<Option<Oid>>,
    garbles: bool,
    /// What the stores have named. A server only learns that with a replacement, but tests ask.
    pub(super) named: BTreeMap<Oid, (Option<Oid>, Segments)>,
    /// A replacement that its store has given up on.
    pub(super) held_up: Option<(Option<Oid>, Replacement)>,
    pub(super) fate: Fate,
    /// How many more requests it answers, if it is about to become unreachable.
    pub(super) requests_left: Option<usize>,
}

/// The requests that a store makes. Each is one transaction, and no two share one.
impl Server {
    /// May come from a copy that lags behind.
    pub(super) fn board(&mut self) -> Option<(Oid, BoardManifest, Segments)> {
        let version = (self.older_copy.take()).unwrap_or(self.published.clone())?;
        let held = self.versions[&version].clone();
        Some((version, held.manifest, held.segments))
    }

    /// Unlike the others, never answered by a copy.
    pub(super) fn is_published(&self, version: Option<&Oid>) -> bool {
        self.published.as_ref() == version
    }

    pub(super) fn content(&self, id: &Oid) -> Option<Vec<u8>> {
        let mut content = self.contents.get(id).cloned()?;
        if self.garbles {
            content.reverse();
        }
        Some(content)
    }

    pub(super) fn includes(&self, version: &Oid, earlier: &Oid) -> bool {
        self.versions_up_to(Some(version)).any(|at| at == *earlier)
    }

    pub(super) fn replace(&mut self, replaced: Option<&Oid>, with: Replacement) -> Answer {
        if self.fate == Fate::Refused {
            return Answer::Refused;
        }
        if self.check_contents().is_err() {
            return Answer::Damaged;
        }
        if self.still_includes(&with.version) {
            return Answer::Published;
        }
        if self.published.as_ref() != replaced {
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
        let manifest = match replaced {
            Some(replaced) => self.versions[replaced].manifest.clone(),
            None => with.manifest.expect("a first version makes the board"),
        };
        let version = Version {
            made_from: replaced.cloned(),
            manifest,
            segments: with.segments,
        };
        self.versions.insert(with.version.clone(), version);
        self.publish(with.version);
        Answer::Published
    }

    fn publish(&mut self, version: Oid) {
        assert_eq!(version.format(), self.format);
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
    pub(super) fn check_contents(&self) -> Result<(), Damaged> {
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
    pub(super) fn without_a_board(format: ObjectFormat) -> Self {
        Self {
            format,
            published: None,
            versions: BTreeMap::new(),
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
    pub(super) fn named(&self, version: &Oid) -> &(Option<Oid>, Segments) {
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
        self.answer_from_a_copy_of(self.made_from());
    }

    pub(super) fn answer_from_a_copy_of(&mut self, version: Option<Oid>) {
        self.older_copy = Some(version);
    }

    pub(super) fn start_over_in(&mut self, format: ObjectFormat) {
        self.format = format;
        let segments = Segments::new();
        let version = name_of_version(&name_of_segments(&segments, format), None, &hex_token(12));
        let first = Version {
            made_from: None,
            manifest: self.versions[self.published.as_ref().unwrap()]
                .manifest
                .clone(),
            segments,
        };
        self.versions.insert(version.clone(), first);
        self.publish(version);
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
        self.replace(replaced.as_ref(), with);
    }

    pub(super) fn publish_on_top(&mut self) {
        let below = self.published.clone().unwrap();
        let mut on_top = self.versions[&below].clone();
        let holding = name_of_segments(&on_top.segments, self.format);
        let version = name_of_version(&holding, Some(&below), &hex_token(12));
        on_top.made_from = Some(below);
        self.versions.insert(version.clone(), on_top);
        self.publish(version);
    }
}
