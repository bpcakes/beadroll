use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::recap::joined;
use beadroll_core::text::printed_text;
use beadroll_git::IoError;

use crate::fs::LockedFile;
use crate::{
    Configuration, Error, FileMode, Settings, Unreadable, Workspace, dir_entries, layout,
    private_dir, read_json_text,
};

const CURSOR: &str = ".recap.json";
const LOCK: &str = ".recap.lock";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unusable {
    pub name: String,
    pub id: Option<String>,
    pub error: Error,
}

pub type Found = Result<Workspace, Unusable>;

pub fn home_stores(settings: &Arc<Settings>) -> Result<Vec<Found>, Error> {
    let mut stores = Vec::new();
    for path in dir_entries(&settings.home()?)? {
        let name = path.file_name().unwrap_or_default();
        let store = (name.to_str()).and_then(|id| {
            Workspace::new(
                Arc::clone(settings),
                id,
                None,
                None,
                Configuration::default(),
            )
            .ok()
        });
        let (shown, id) = (
            printed_text(name.as_bytes()),
            store.as_ref().map(|ws| ws.id.clone()),
        );
        let unusable = |error: Error| Unusable {
            name: shown.clone(),
            id: id.clone(),
            error,
        };
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                stores.push(Err(unusable(IoError::at(&error, &path).into())));
                continue;
            }
        }
        let events = path.join(layout::EVENTS);
        match std::fs::metadata(&events) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                let why = format!("{} is not a directory", events.display());
                stores.push(Err(unusable(Error::io_message(why))));
                continue;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                stores.push(Err(unusable(IoError::at(&error, &events).into())));
                continue;
            }
        }
        stores.push(store.ok_or_else(|| {
            unusable(Error::Config(format!(
                "{} holds a journal, but bead made no store there: its name is not a workspace id",
                path.display()
            )))
        }));
    }
    Ok(stores)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    Shown(Vec<EventId>),
    Owed(u64),
}

impl Mark {
    fn with(self, theirs: &Mark, placed: &[EventId]) -> Mark {
        match (self, theirs) {
            (Mark::Shown(ours), Mark::Shown(theirs)) => Mark::Shown(joined(&ours, placed, theirs)),
            (Mark::Owed(_), shown @ Mark::Shown(_)) => shown.clone(),
            (shown @ Mark::Shown(_), Mark::Owed(_)) => shown,
            (Mark::Owed(ours), Mark::Owed(theirs)) => Mark::Owed(ours.min(*theirs)),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecapCursor {
    pub at: Option<u64>,
    pub marks: BTreeMap<String, Mark>,
}

impl RecapCursor {
    pub fn read(settings: &Settings) -> Result<RecapCursor, Error> {
        read_cursor(&settings.home()?.join(CURSOR))
    }

    pub fn save(
        &self,
        settings: &Settings,
        marks: BTreeMap<String, (Mark, Vec<EventId>)>,
        at: Option<u64>,
    ) -> Result<(), Error> {
        settings.failpoints.hit("recap.before-save");
        let home = settings.home()?;
        private_dir(&home, &settings.failpoints)?;
        let lock = LockedFile::open(&home.join(LOCK))?;
        let path = home.join(CURSOR);
        let mut now = read_cursor(&path)?;
        for (id, (mark, placed)) in marks {
            let mark = match now.marks.get(&id) {
                Some(theirs) if Some(theirs) != self.marks.get(&id) => mark.with(theirs, &placed),
                _ => mark,
            };
            now.marks.insert(id, mark);
        }
        if let Some(at) = at {
            now.at = Some(now.at.map_or(at, |was| was.max(at)));
        }
        let text = json::write(&now.to_value(), Format::COMPACT)?;
        let written = crate::write_atomic(
            &path,
            text.as_bytes(),
            FileMode::Private,
            &settings.failpoints,
        );
        drop(lock);
        written
    }

    fn to_value(&self) -> Value {
        let number = |n: u64| Value::from(i64::try_from(n).unwrap_or(i64::MAX));
        let workspaces: Object = (self.marks.iter())
            .map(|(id, mark)| {
                let entry = match mark {
                    Mark::Shown(frontier) => {
                        let frontier: Vec<String> =
                            frontier.iter().map(EventId::to_string).collect();
                        Fields::new().with("frontier", frontier).into_value()
                    }
                    Mark::Owed(since) => Fields::new().with("since", number(*since)).into_value(),
                };
                (id.clone(), entry)
            })
            .collect();
        Fields::new()
            .with("version", 1_i64)
            .with("at", self.at.map_or(Value::Null, number))
            .with("workspaces", workspaces)
            .into_value()
    }
}

fn read_cursor(path: &Path) -> Result<RecapCursor, Error> {
    let bad = |why: &str| {
        Error::io_message(format!(
            "{} cannot be used ({why}): repair it, or remove it to start again from the last 24 \
             hours",
            path.display()
        ))
    };
    let value = match read_json_text(path) {
        Ok(value) => value,
        Err(Unreadable::Missing) => return Ok(RecapCursor::default()),
        Err(Unreadable::Other(why)) => return Err(bad(&why)),
    };
    let object = (value.as_object())
        .filter(|object| object.len() == 3 && object.get("version") == Some(&Value::from(1)))
        .ok_or_else(|| bad("not a version 1 cursor"))?;
    let at = match object.get("at") {
        Some(Value::Null) => None,
        at => Some(count(at).ok_or_else(|| bad("at is not a time"))?),
    };
    let workspaces = (object.get("workspaces").and_then(Value::as_object))
        .ok_or_else(|| bad("workspaces is not an object"))?;
    let mut marks = BTreeMap::new();
    for (id, entry) in workspaces {
        let entry = (entry.as_object())
            .filter(|entry| entry.len() == 1)
            .ok_or_else(|| bad("a workspace's mark is not one"))?;
        let mark = match (entry.get("frontier"), entry.get("since")) {
            (Some(frontier), None) => Mark::Shown(
                (frontier.as_array())
                    .ok_or_else(|| bad("a frontier is not a list"))?
                    .iter()
                    .map(|event| event.as_str().and_then(EventId::parse))
                    .collect::<Option<Vec<EventId>>>()
                    .ok_or_else(|| bad("a frontier names something not an event id"))?,
            ),
            (None, since @ Some(_)) => {
                Mark::Owed(count(since).ok_or_else(|| bad("since is not a time"))?)
            }
            _ => return Err(bad("a workspace's mark is not one")),
        };
        marks.insert(id.clone(), mark);
    }
    Ok(RecapCursor { at, marks })
}

fn count(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Int(int)) => u64::try_from(int.as_i128()).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
