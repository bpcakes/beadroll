use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use crate::id::EventId;
use crate::json::Object;

use super::small::IdMap;

mod tags;

pub use tags::DepTags;

/// ```compile_fail,E0423
/// let _ = beadroll_core::state::TargetText(Box::<str>::from("01a11621-e285-7398-ab1c-b9af4864eaa2"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetText(Box<str>);

impl TargetText {
    pub fn new(text: &str) -> Option<TargetText> {
        EventId::parse(text)
            .is_none()
            .then(|| TargetText(text.into()))
    }

    pub(crate) fn from_string(text: String) -> Option<TargetText> {
        EventId::parse(&text)
            .is_none()
            .then(|| TargetText(text.into_boxed_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for TargetText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for TargetText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for TargetText {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TargetText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Id(EventId),
    Text(TargetText),
}

impl Target {
    pub fn of(text: &str) -> Target {
        match EventId::parse(text) {
            Some(id) => Target::Id(id),
            None => Target::Text(TargetText(text.into())),
        }
    }

    pub(crate) fn from_string(text: String) -> Target {
        match EventId::parse(&text) {
            Some(id) => Target::Id(id),
            None => Target::Text(TargetText(text.into_boxed_str())),
        }
    }

    pub(crate) fn text(text: String) -> Option<Target> {
        TargetText::from_string(text).map(Target::Text)
    }

    pub fn id(&self) -> Option<EventId> {
        match self {
            Target::Id(id) => Some(*id),
            Target::Text(_) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Target::Text(text) if text.is_empty())
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Id(id) => id.fmt(f),
            Target::Text(text) => f.write_str(text),
        }
    }
}

impl Ord for Target {
    fn cmp(&self, other: &Target) -> Ordering {
        match (self, other) {
            (Target::Id(a), Target::Id(b)) => a.cmp(b),
            (Target::Text(a), Target::Text(b)) => a.cmp(b),
            (Target::Id(a), Target::Text(b)) => a.to_string().as_str().cmp(b.as_str()),
            (Target::Text(a), Target::Id(b)) => a.as_str().cmp(b.to_string().as_str()),
        }
    }
}

impl PartialOrd for Target {
    fn partial_cmp(&self, other: &Target) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Edge {
    pub(crate) to: Target,
    pub(crate) kind: Arc<str>,
}

impl Edge {
    pub fn to(&self) -> &Target {
        &self.to
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub(crate) fn is(&self, to: &Target, kind: &str) -> bool {
        self.to == *to && *self.kind == *kind
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta(pub(crate) Option<Box<Object>>);

impl Meta {
    pub(crate) fn of(members: Object) -> Meta {
        Meta(Some(Box::new(members)))
    }

    pub fn members(&self) -> Option<&Object> {
        self.0.as_deref()
    }
}

#[derive(Clone, Copy)]
pub struct Deps<'a>(pub(super) &'a DepTags);

impl<'a> Deps<'a> {
    pub fn iter(self) -> DepsIter<'a> {
        let earliest: fn(_) -> _ = earliest;
        self.0.into_iter().filter_map(earliest)
    }

    pub fn keys(self) -> impl Iterator<Item = &'a Edge> {
        self.iter().map(|(edge, _)| edge)
    }

    pub fn get(self, to: &Target, kind: &str) -> Option<&'a Meta> {
        let tags = self.0.get(to, kind)?;
        tags.first().map(|(_, meta)| meta)
    }

    pub fn contains(self, to: &Target, kind: &str) -> bool {
        self.get(to, kind).is_some()
    }

    pub fn len(self) -> usize {
        self.iter().count()
    }

    pub fn is_empty(self) -> bool {
        self.iter().next().is_none()
    }
}

impl<'a> IntoIterator for Deps<'a> {
    type Item = (&'a Edge, &'a Meta);
    type IntoIter = DepsIter<'a>;

    fn into_iter(self) -> DepsIter<'a> {
        self.iter()
    }
}

pub(crate) type DepsIter<'a> = std::iter::FilterMap<
    <&'a DepTags as IntoIterator>::IntoIter,
    fn((&'a Edge, &'a IdMap<Meta>)) -> Option<(&'a Edge, &'a Meta)>,
>;

fn earliest<'a>((edge, tags): (&'a Edge, &'a IdMap<Meta>)) -> Option<(&'a Edge, &'a Meta)> {
    tags.first().map(|(_, meta)| (edge, meta))
}

impl fmt::Debug for Deps<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_an_id_exactly_when_its_text_is_an_ids_spelling_and_shows_that_text() {
        let id = "01a11621-e285-7398-ab1c-b9af4864eaa2";
        for (text, typed) in [
            (id, true),
            ("01A11621-E285-7398-AB1C-B9AF4864EAA2", false),
            ("01a11621-e285-7398-ab1c-b9af4864eaa2 ", false),
            ("ex-a1b2", false),
            ("", false),
        ] {
            let target = Target::of(text);
            assert_eq!(target.id().is_some(), typed, "{text:?}");
            assert_eq!(target.to_string(), text);
            assert_eq!(Target::text(text.to_owned()).is_some(), !typed, "{text:?}");
            match TargetText::new(text) {
                Some(plain) => {
                    assert!(!typed, "{text:?}");
                    assert_eq!(plain.as_str(), text);
                    assert_eq!(&*plain, text);
                    assert_eq!(plain.to_string(), text);
                }
                None => assert!(typed, "{text:?}"),
            }
        }
    }

    #[test]
    fn targets_order_as_their_texts_do() {
        let texts = [
            "",
            "01a11621-e285-7398-ab1c-b9af4864eaa2",
            "01a11621-e285-7398-ab1c-b9af4864eaa3",
            "01a11621-e285-7398-ab1c-b9af4864eaa2x",
            "01a11621-e285",
            "01A11621-E285-7398-AB1C-B9AF4864EAA2",
            "ex-a1b2",
            "ffffffff-ffff-ffff-ffff-ffffffffffff",
            "fffffffg",
            "~",
            "é",
        ];
        for a in texts {
            for b in texts {
                assert_eq!(Target::of(a).cmp(&Target::of(b)), a.cmp(b), "{a:?} {b:?}");
            }
        }
    }
}
