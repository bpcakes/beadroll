use std::fmt;
use std::hash::{BuildHasher, RandomState};

use hashbrown::HashTable;

use crate::work::{Work, tally};

use super::super::small::{IdMap, room_for_one};
use super::{Edge, Meta, Target};

pub(crate) const LISTED: usize = if cfg!(test) { 1 } else { 16 };

const SEARCHES: u8 = if cfg!(test) { 1 } else { 12 };

type Entry = (Edge, IdMap<Meta>);

#[derive(Clone, Default)]
pub struct DepTags {
    entries: Vec<Entry>,
    index: Option<Box<Index>>,
}

#[derive(Clone)]
struct Index {
    places: HashTable<usize>,
    hasher: RandomState,
    searched: u8,
}

impl DepTags {
    pub(crate) fn from_entries(entries: Vec<Entry>) -> DepTags {
        let index = (entries.len() > LISTED).then(|| Box::new(Index::unbuilt()));
        DepTags { entries, index }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn indexed(&self) -> bool {
        self.built().is_some()
    }

    pub fn iter(&self) -> <&DepTags as IntoIterator>::IntoIter {
        self.into_iter()
    }

    /// Each active edge carries the metadata of its surviving tag with the smallest
    /// [`EventId`](crate::id::EventId).
    pub fn active(&self) -> impl Iterator<Item = (&Edge, &Meta)> {
        self.iter()
            .filter_map(|(edge, tags)| tags.first().map(|(_, meta)| (edge, meta)))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Edge> {
        self.entries.iter().map(|(edge, _)| edge)
    }

    pub fn values(&self) -> impl Iterator<Item = &IdMap<Meta>> {
        self.entries.iter().map(|(_, tags)| tags)
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut IdMap<Meta>> {
        self.entries.iter_mut().map(|(_, tags)| tags)
    }

    pub fn get(&self, to: &Target, kind: &str) -> Option<&IdMap<Meta>> {
        let at = match self.built() {
            Some(index) => {
                let hash = index.hash(to);
                index.first(&self.entries, hash, to, |edge| *edge.kind == *kind)
            }
            None => self.entries.iter().position(|(edge, _)| {
                tally(Work::Probe, 1);
                edge.is(to, kind)
            }),
        };
        self.entries.get(at?).map(|(_, tags)| tags)
    }

    pub(crate) fn added(&mut self, edge: Edge) -> &mut IdMap<Meta> {
        self.ready_to_change();
        let hash = self.built().map(|index| index.hash(&edge.to));
        let found = match (self.built(), hash) {
            (Some(index), Some(hash)) => {
                index.first(&self.entries, hash, &edge.to, |was| was.kind == edge.kind)
            }
            _ => self.entries.iter().position(|(was, _)| {
                tally(Work::Probe, 1);
                *was == edge
            }),
        };
        let at = match found {
            Some(at) => at,
            None => {
                let at = self.entries.len();
                room_for_one(&mut self.entries);
                self.entries.push((edge, IdMap::default()));
                if let (Some(index), Some(hash)) = (self.index.as_deref_mut(), hash) {
                    index.place(&self.entries, hash, at);
                }
                at
            }
        };
        &mut self.entries[at].1
    }

    pub(crate) fn for_each_to(
        &mut self,
        to: &Target,
        mut change: impl FnMut(&Edge, &mut IdMap<Meta>),
    ) {
        self.ready_to_change();
        match self.built() {
            Some(index) => {
                for at in index.on(&self.entries, to) {
                    if let Some((edge, tags)) = self.entries.get_mut(at) {
                        change(edge, tags);
                    }
                }
            }
            None => {
                for (edge, tags) in &mut self.entries {
                    tally(Work::Probe, 1);
                    if edge.to == *to {
                        change(edge, tags);
                    }
                }
            }
        }
    }

    fn built(&self) -> Option<&Index> {
        self.index.as_deref().filter(|index| index.built())
    }

    fn ready_to_change(&mut self) {
        let build = match self.index.as_deref_mut() {
            Some(index) if index.built() => false,
            Some(index) if index.searched < SEARCHES => {
                index.searched += 1;
                false
            }
            Some(_) => true,
            None => self.entries.len() > LISTED,
        };
        if build {
            self.index = Some(Box::new(Index::of(&self.entries)));
        }
    }
}

impl Index {
    fn unbuilt() -> Index {
        Index {
            places: HashTable::new(),
            hasher: RandomState::new(),
            searched: 0,
        }
    }

    fn of(entries: &[Entry]) -> Index {
        tally(Work::Probe, entries.len());
        let mut index = Index {
            places: HashTable::with_capacity(entries.len() + 1),
            hasher: RandomState::new(),
            searched: 0,
        };
        for (at, (edge, _)) in entries.iter().enumerate() {
            let hash = index.hash(&edge.to);
            index.place(entries, hash, at);
        }
        index
    }

    fn built(&self) -> bool {
        !self.places.is_empty()
    }

    fn hash(&self, to: &Target) -> u64 {
        self.hasher.hash_one(to)
    }

    fn place(&mut self, entries: &[Entry], hash: u64, at: usize) {
        let Index { places, hasher, .. } = self;
        places.insert_unique(hash, at, |&place| hash_at(hasher, entries, place));
    }

    fn on(&self, entries: &[Entry], to: &Target) -> Vec<usize> {
        tally(Work::Probe, 1);
        let mut places: Vec<usize> = (self.places.iter_hash(self.hash(to)))
            .copied()
            .filter(|&at| {
                tally(Work::Probe, 1);
                entries.get(at).is_some_and(|(edge, _)| edge.to == *to)
            })
            .collect();
        places.sort_unstable();
        places
    }

    fn first(
        &self,
        entries: &[Entry],
        hash: u64,
        to: &Target,
        mut wanted: impl FnMut(&Edge) -> bool,
    ) -> Option<usize> {
        tally(Work::Probe, 1);
        (self.places.iter_hash(hash))
            .copied()
            .filter(|&at| {
                tally(Work::Probe, 1);
                (entries.get(at)).is_some_and(|(edge, _)| edge.to == *to && wanted(edge))
            })
            .min()
    }
}

fn hash_at(hasher: &RandomState, entries: &[Entry], place: usize) -> u64 {
    entries
        .get(place)
        .map_or(0, |(edge, _)| hasher.hash_one(&edge.to))
}

impl PartialEq for DepTags {
    fn eq(&self, other: &DepTags) -> bool {
        self.entries == other.entries
    }
}

impl fmt::Debug for DepTags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DepTags").field(&self.entries).finish()
    }
}

impl<'a> IntoIterator for &'a DepTags {
    type Item = (&'a Edge, &'a IdMap<Meta>);
    type IntoIter = std::iter::Map<std::slice::Iter<'a, Entry>, fn(&'a Entry) -> Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(edge, tags)| (edge, tags))
    }
}

#[cfg(test)]
mod tests;
