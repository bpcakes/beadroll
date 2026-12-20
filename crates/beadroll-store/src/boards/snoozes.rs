use std::collections::BTreeMap;

use beadroll_core::board::{ActionableTag, BoardCaller, BoardProjection, PendingItem};
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::text::is_lower_hex;
use beadroll_core::time::MAX_MILLIS;
use sha2::{Digest as _, Sha256};

use super::io::{
    encode_u64, open_existing_dir_nofollow, read_regular_json_at, require_str, require_u64,
    write_existing_atomic,
};
use super::requests::{include_event, include_tag};
use super::{BoardStore, BoardWsLock};
use crate::{Error, layout};

const MAX_SNOOZES: usize = 4096;
const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Reminder {
    since_ms: u64,
    until_ms: u64,
    request: String,
}

type Records = BTreeMap<(String, EventId), Reminder>;

pub struct BoardSnoozes(BTreeMap<EventId, Reminder>);

fn owner(caller: &BoardCaller) -> String {
    format!("{:x}", Sha256::digest(caller.key()))
}

// A normal comment leaves a reminder in place. Changing a handoff, restoring a
// retracted request, reopening or escalating the thread must surface it again.
fn request_digest(
    projection: &BoardProjection,
    uid: EventId,
    tags: &[ActionableTag],
) -> Option<String> {
    let thread = projection.thread(uid)?;
    if tags.is_empty() || projection.root_retracted(uid) {
        return None;
    }
    let mut hash = Sha256::new();
    include_event(&mut hash, projection, b't', uid);
    for (&id, _) in &thread.status_heads {
        include_event(&mut hash, projection, b's', id);
    }
    for (&id, _) in &thread.kind_heads {
        include_event(&mut hash, projection, b'k', id);
    }
    for id in std::iter::once(uid).chain(
        thread
            .await_ops
            .iter()
            .map(|op| op.event_id)
            .filter(|&id| id != uid),
    ) {
        if let Some(message) = projection.message(id) {
            for (&head, _) in &message.retract_heads {
                include_event(&mut hash, projection, b'r', head);
            }
        }
    }
    for tag in tags {
        include_event(&mut hash, projection, b'a', tag.event_id);
        include_tag(&mut hash, tag);
    }
    Some(format!("{:x}", hash.finalize()))
}

impl BoardSnoozes {
    /// Read-only, including on expiry. Prime uses this without taking any locks.
    pub fn load(store: &BoardStore, caller: &BoardCaller, now_ms: u64) -> Result<Self, Error> {
        let owner = owner(caller);
        let entries = load_records(store)?
            .into_iter()
            .filter_map(|((who, uid), reminder)| {
                (who == owner && reminder.since_ms <= now_ms && now_ms < reminder.until_ms)
                    .then_some((uid, reminder))
            })
            .collect();
        Ok(Self(entries))
    }

    pub fn until(&self, projection: &BoardProjection, item: &PendingItem) -> Option<u64> {
        let reminder = self.0.get(&item.thread_uid)?;
        let digest = request_digest(projection, item.thread_uid, &item.actionable.tags)?;
        (reminder.request == digest).then_some(reminder.until_ms)
    }
}

impl BoardWsLock<'_> {
    pub fn update_snooze(
        &self,
        projection: &BoardProjection,
        caller: &BoardCaller,
        uid: EventId,
        now_ms: u64,
        until_ms: Option<u64>,
    ) -> Result<bool, Error> {
        let key = (owner(caller), uid);
        let mut entries = load_records(self.store())?;
        entries.retain(|_, reminder| reminder.until_ms > now_ms);
        if let Some(until_ms) = until_ms {
            if until_ms <= now_ms || until_ms > MAX_MILLIS {
                return Err(Error::Validation("invalid snooze deadline".to_owned()));
            }
            let tags = projection.actionable_for(uid, caller.handle()).tags;
            let Some(request) = request_digest(projection, uid, &tags) else {
                return Err(Error::Validation(format!(
                    "this thread has no pending request for {}",
                    caller.handle()
                )));
            };
            let reminder = Reminder {
                since_ms: now_ms,
                until_ms,
                request,
            };
            if entries.get(&key) == Some(&reminder) {
                return Ok(false);
            }
            entries.insert(key, reminder);
            if entries.len() > MAX_SNOOZES {
                return Err(Error::Validation(format!(
                    "this board has {MAX_SNOOZES} local reminders. Clear a snooze before adding another"
                )));
            }
        } else if entries.remove(&key).is_none() {
            return Ok(false);
        }
        let bytes = encode(self.store(), entries)?;
        write_existing_atomic(
            self.store().dir(),
            layout::BOARD_SNOOZES,
            &bytes,
            MAX_BYTES,
            &self.workspace().settings.failpoints,
        )?;
        Ok(true)
    }
}

fn checksum(records: &Value) -> Result<String, Error> {
    let compact = json::write(records, Format::COMPACT)?;
    Ok(format!("{:x}", Sha256::digest(compact)))
}

fn encode(store: &BoardStore, entries: Records) -> Result<Vec<u8>, Error> {
    let rows = entries
        .into_iter()
        .map(|((who, uid), reminder)| {
            Fields::new()
                .with("caller", who)
                .with("uid", uid)
                .with("since_ms", encode_u64(reminder.since_ms))
                .with("until_ms", encode_u64(reminder.until_ms))
                .with("request", reminder.request)
                .into_value()
        })
        .collect();
    let records = Value::Array(rows);
    let value = Fields::new()
        .with("version", 1i64)
        .with("store", store.dir_name())
        .with("checksum", checksum(&records)?)
        .with("records", records)
        .into_value();
    Ok(json::write(&value, Format::COMPACT)?.into_bytes())
}

fn load_records(store: &BoardStore) -> Result<Records, Error> {
    let dir = open_existing_dir_nofollow(store.dir())?;
    let Some(file) = read_regular_json_at(&dir, store.dir(), layout::BOARD_SNOOZES, MAX_BYTES)?
    else {
        return Ok(Records::new());
    };
    let path = store.dir().join(layout::BOARD_SNOOZES);
    let invalid = || Error::Config(format!("{}: invalid local reminders", path.display()));
    let records = file.get("records").ok_or_else(invalid)?;
    let rows = records.as_array().ok_or_else(invalid)?;
    if file.len() != 4
        || require_u64(&file, "version", &path)? != 1
        || require_str(&file, "store", &path)? != store.dir_name()
        || rows.len() > MAX_SNOOZES
        || require_str(&file, "checksum", &path)? != checksum(records)?
    {
        return Err(invalid());
    }
    let mut entries = Records::new();
    for row in rows {
        let row = row.as_object().ok_or_else(invalid)?;
        let digest = |field| {
            let text = require_str(row, field, &path)?;
            (text.len() == 64 && is_lower_hex(text.as_bytes()))
                .then(|| text.to_owned())
                .ok_or_else(invalid)
        };
        let uid = EventId::parse(require_str(row, "uid", &path)?).ok_or_else(invalid)?;
        let key = (digest("caller")?, uid);
        let reminder = Reminder {
            since_ms: require_u64(row, "since_ms", &path)?,
            until_ms: require_u64(row, "until_ms", &path)?,
            request: digest("request")?,
        };
        if row.len() != 5
            || reminder.since_ms >= reminder.until_ms
            || reminder.until_ms > MAX_MILLIS
            || entries.insert(key, reminder).is_some()
        {
            return Err(invalid());
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use beadroll_core::board::{ActorMeta, BoardEvent, BoardOp, encode_board_event};
    use beadroll_git::Deadline;

    use super::*;
    use crate::boards::tests::{install_team_board_with_default, locked_projection, test_settings};
    use crate::boards::{SetDefault, append_board_events_locked};
    use crate::testing::id_at;

    #[test]
    fn reminders_use_a_half_open_wall_clock_interval_and_never_mutate_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = test_settings(tmp.path());
        let (binding, store) = install_team_board_with_default(&settings, SetDefault::MakeDefault);
        let lock = store.lock_ws(Deadline::Never, None).unwrap();
        let uid = id_at(1_000, 1);
        let event = BoardEvent {
            id: uid,
            replica: binding.replica,
            deps: vec![],
            actor: ActorMeta::named("alice"),
            op: BoardOp::ThreadOpen {
                channel: "general".to_owned(),
                body: "Ready?".to_owned(),
                kind: "question".to_owned(),
                awaiting: vec!["bob".to_owned()],
            },
        };
        append_board_events_locked(&lock, &[encode_board_event(&event).unwrap()]).unwrap();
        let projection = locked_projection(&lock);
        let caller = BoardCaller::by_handle("bob").unwrap();
        let pending = projection.pending_for(caller.handle());
        let read = |now| {
            BoardSnoozes::load(&store, &caller, now)
                .unwrap()
                .until(&projection, &pending[0])
        };
        assert_eq!(read(9), None);
        let path = store.dir().join(layout::BOARD_SNOOZES);
        assert!(!path.exists());
        assert!(
            lock.update_snooze(&projection, &caller, uid, 10, Some(20))
                .unwrap()
        );
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(read(9), None);
        assert_eq!(read(10), Some(20));
        assert_eq!(read(19), Some(20));
        assert_eq!(read(20), None);
        assert_eq!(read(21), None);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(
            lock.update_snooze(&projection, &caller, uid, 20, Some(20))
                .is_err()
        );
        assert!(
            lock.update_snooze(&projection, &caller, uid, 20, Some(MAX_MILLIS + 1))
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let changed = String::from_utf8(bytes)
            .unwrap()
            .replace("\"until_ms\":20", "\"until_ms\":30");
        std::fs::write(&path, changed).unwrap();
        assert!(BoardSnoozes::load(&store, &caller, 19).is_err());
    }
}
