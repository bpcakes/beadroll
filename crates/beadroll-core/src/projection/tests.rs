pub(crate) mod awaiting;
mod batches;
mod causes;
mod chained;
mod compacted;
mod copied;
mod edges;
mod fields;
mod finished;
pub(crate) mod fixture;
mod flawed;
mod followed;
mod forged;
mod groups;
mod handoffs;
mod hostile;
mod known;
mod lines;
mod marked;
mod numbered;
pub(crate) mod owned;
mod reported;
mod shown;
mod taken;
mod texts_once;
mod world;

use taken::differential;
pub(crate) use world::history;
use world::{MACHINES, Machine, World, Written, load, records, str_of};

use super::parts::Copying;
use super::{Appended, Causes, Extended, Projection, decode_state};
use crate::id::EventId;
use crate::projection::parts::Compaction;
use crate::state::{KeySpace, State};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryKind {
    Valid,
    Flawed,
    Chained,
}

pub(crate) use beadroll_test_support::values::Rng;

impl Projection {
    fn about(&self, batch: &Appended) -> Vec<EventId> {
        batch
            .readable()
            .map_or_else(Vec::new, |batch| batch.about(self))
    }

    fn extend_from(mut self, file: &[u8], batch: impl Into<Appended>) -> Option<Self> {
        let batch = batch.into();
        let about = self.about(&batch);
        read_in(self.state_mut(), file, Some(about));
        match self.extend(batch).unwrap() {
            Extended::Applied(extended) => Some(*extended),
            Extended::Replay => None,
        }
    }

    pub(crate) fn extend(self, records: impl Into<Appended>) -> Result<Extended, KeySpace> {
        match records.into().into_readable() {
            Some(batch) => self.extend_readable(batch),
            None => Ok(Extended::Replay),
        }
    }
}

pub(crate) fn same(a: &State, b: &State) -> bool {
    let conflicts = |st: &State| -> Vec<String> {
        (st.issues.values())
            .map(|issue| format!("{:?}", st.conflicts(issue.hydrated().unwrap())))
            .collect()
    };
    conflicts(a) == conflicts(b)
        && a.chain_breaks() == b.chain_breaks()
        && a.prefix == b.prefix
        && a.name == b.name
        && a.issues.iter().eq(b.issues.iter())
        && a.issues()
            .map(|i| i.labels())
            .eq(b.issues().map(|i| i.labels()))
        && a.by_key.iter().eq(b.by_key.iter())
        && a.renames == b.renames
        && a.integrity == b.integrity
        && a.pending == b.pending
        && a.placed_heads == b.placed_heads
        && a.orphans == b.orphans
        && a.unapplied == b.unapplied
        && a.comment_count == b.comment_count
        && a.last_by_thread.iter().eq(b.last_by_thread.iter())
        && a.last_by_owner.iter().eq(b.last_by_owner.iter())
        && a.children == b.children
        && awaiting(a).is_some_and(|listed| Some(listed) == awaiting(b))
}

#[derive(PartialEq, Eq)]
struct AwaitedAt {
    key: String,
    uid: EventId,
    at: usize,
}

fn awaiting(state: &State) -> Option<Vec<AwaitedAt>> {
    (state.awaiting.listed(&state.issues).into_iter())
        .map(|entry| {
            Some(AwaitedAt {
                key: entry.key,
                uid: entry.uid,
                at: entry.at?,
            })
        })
        .collect()
}

type TextFile = Vec<u8>;

fn read_in(state: &mut State, file: &[u8], uids: Option<Vec<EventId>>) {
    let wanted = match uids {
        Some(uids) => state.wanted_texts(uids),
        None => state.all_wanted_texts(),
    };
    for (uid, place) in wanted {
        state
            .read_texts(uid, place, place.bytes_in(file).unwrap())
            .unwrap();
    }
}

fn whole(projection: &Projection, file: &[u8]) -> Projection {
    let mut whole = projection.clone();
    read_in(whole.state_mut(), file, None);
    whole
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteBack {
    Encoded,
    Uncompacted,
    Compacted,
}

impl WriteBack {
    pub(super) const EVERY: [WriteBack; 3] = [
        WriteBack::Encoded,
        WriteBack::Uncompacted,
        WriteBack::Compacted,
    ];

    fn compacts(self, projection: &Projection) -> bool {
        let since = projection.known() - projection.compacted();
        match self {
            WriteBack::Encoded => since * 8 > projection.compacted(),
            WriteBack::Compacted => true,
            WriteBack::Uncompacted => false,
        }
    }
}

fn read_back(projection: &Projection, file: &mut TextFile, back: WriteBack) -> Projection {
    let compacts = back.compacts(projection);
    let (encoded, _) = match back {
        WriteBack::Encoded => projection.encode(file.len() as u64),
        _ => projection.encode_with(
            file.len() as u64,
            if compacts {
                Compaction::Compact
            } else {
                Compaction::Keep
            },
        ),
    };
    let (written, _) = projection.encode_copying(
        file.len() as u64,
        if compacts {
            Compaction::Compact
        } else {
            Compaction::Keep
        },
        Copying::Nothing,
    );
    for (part, copied, written) in [
        ("state", &encoded.state, &written.state),
        ("index", &encoded.index, &written.index),
    ] {
        let differs = (copied.iter().zip(written.iter())).position(|(a, b)| a != b);
        assert!(
            copied == written,
            "the {part} part copied differs from the one written, at byte {differs:?} of {}",
            copied.len()
        );
    }
    file.extend_from_slice(&encoded.texts);
    let decoded = Projection::decode(encoded.clone()).unwrap();
    assert!(decoded.state().issues().all(|issue| !issue.texts().here()));
    let kept = decoded.kept.as_deref().unwrap();
    for table in [&kept.state_table, &kept.index_table] {
        let once = |at: usize| !table.names[..at].contains(&table.names[at]);
        assert!((0..table.names.len()).all(once), "{:?}", table.names);
        let values: Vec<Vec<u8>> = table
            .values
            .iter()
            .map(|v| super::codec::bytes_of(v))
            .collect();
        let once = |at: usize| !values[..at].contains(&values[at]);
        assert!((0..values.len()).all(once), "{:?}", table.values);
    }
    let original = whole(projection, file);
    let read = whole(&decoded, file);
    assert!(same(read.state(), original.state()));
    assert_eq!(decoded.placed_heads(), projection.placed_heads());
    assert_eq!(
        edges::metadata(read.state()),
        edges::metadata(original.state())
    );
    assert!(known::knows_alike(
        &decoded,
        projection,
        if compacts {
            Compaction::Compact
        } else {
            Compaction::Keep
        }
    ));
    let mut state = decode_state(&encoded.state).unwrap();
    assert_eq!(state.placed_heads(), projection.placed_heads());
    assert!(known::knows_writers_alone(&state, projection));
    assert_eq!(edges::outline(&state), edges::outline(original.state()));
    let some: Vec<EventId> = state.issues.keys().copied().step_by(2).collect();
    let mut partly = state.clone();
    read_in(&mut partly, file, Some(some.clone()));
    owned::read_alike(&partly, original.state(), &some);
    read_in(&mut state, file, None);
    assert!(same(&state, original.state()));
    assert_eq!(edges::metadata(&state), edges::metadata(original.state()));
    decoded
}

fn equal(extended: &Projection, full: &Projection) -> bool {
    same(extended.state(), full.state())
        && answers_alike(extended, full.state())
        && (MACHINES.iter()).all(|machine| extended.causes_for(machine) == full.causes_for(machine))
        && extended.heads == full.heads
        && extended.placed_heads() == full.placed_heads()
        && extended.ids == full.ids
        && extended.lengths == full.lengths
        && extended.lasts == full.lasts
        && extended.tails == full.tails
        && extended.open == full.open
}

fn answers_alike(projection: &Projection, state: &State) -> bool {
    let mut named = super::named(projection.state());
    named.extend(projection.heads.iter().copied());
    (named.iter()).all(|id| {
        projection.state().who(*id) == state.who(*id)
            && (projection.heads.iter())
                .all(|head| projection.state().saw(*head, *id) == state.saw(*head, *id))
    })
}

#[test]
fn every_extension_is_replays_answer_or_declined() {
    let tally = differential(0..40, HistoryKind::Valid);
    assert!(
        tally.declined.is_empty(),
        "local writes declined in seeds {:?}",
        tally.declined
    );
    assert!(tally.merged > 50, "{} merges taken in", tally.merged);
    assert_eq!(tally.closed, 0);
    assert!(
        tally.deferred > 500 && tally.longest >= 8,
        "{} extensions by several batches, {} at most",
        tally.deferred,
        tally.longest
    );
    assert!(
        tally.uncompacted > 500 && tally.unnamed >= 20,
        "{} write-backs left events the state no longer names, {} at most",
        tally.uncompacted,
        tally.unnamed
    );
    assert!(
        tally.left > 200 && tally.cut > 200,
        "the store's write-backs: {} left such events, {} compacted",
        tally.left,
        tally.cut
    );
    edges::pinned("plain", &tally.answers);
    tally.drawn.enough();
    assert!(tally.seen.more_than(5), "{:?}", tally.seen);
    assert_eq!(tally.owned, owned::DIFFERENTIAL, "{:#x}", tally.owned);
    tally.marked.enough();
}

#[test]
fn unconfirmed_entries_round_trip_through_projection_codec() {
    use crate::json::Fields;
    use crate::op::OpName;
    use crate::state::Unconfirmed;

    let mut projection = super::project(fixture::journal(&fixture::base())).unwrap();
    let uid = fixture::event_id(2);
    let first_id = fixture::event_id(10);
    let second_id = fixture::event_id(11);
    let with_where = Fields::new()
        .with("id", fixture::id(10))
        .with("replica", "aa000001")
        .with(
            "actor",
            Fields::new()
                .with("agent", "codex")
                .with("thread", "thr-one"),
        )
        .with("op", "claim")
        .with("issue", fixture::id(2))
        .with(
            "where",
            Fields::new()
                .with("branch", "feat/check")
                .with("commit", "0123456789abcdef"),
        )
        .into_value();
    let without_where = Fields::new()
        .with("id", fixture::id(11))
        .with("replica", "bb000002")
        .with(
            "actor",
            Fields::new()
                .with("agent", "claude")
                .with("thread", "thr-two"),
        )
        .with("op", "release")
        .with("issue", fixture::id(2))
        .into_value();
    let malformed_id = Fields::new()
        .with("id", "not-a-uuid")
        .with("replica", "bb000002")
        .with("op", "release")
        .with("issue", fixture::id(2))
        .into_value();
    assert!(!projection.state_mut().add_unconfirmed(&malformed_id));
    assert!(projection.state_mut().add_unconfirmed(&with_where));
    assert!(projection.state_mut().add_unconfirmed(&without_where));

    let expected = vec![
        Unconfirmed {
            event: first_id,
            op: OpName::Claim,
            by: "codex:thr-one@aa000001".to_owned(),
            where_: Some(
                Fields::new()
                    .with("branch", "feat/check")
                    .with("commit", "0123456789abcdef")
                    .into_value(),
            ),
        },
        Unconfirmed {
            event: second_id,
            op: OpName::Release,
            by: "claude:thr-two@bb000002".to_owned(),
            where_: None,
        },
    ];
    assert_eq!(expected[0].at(), crate::time::event_time(first_id.millis()));
    assert_eq!(
        expected[1].at(),
        crate::time::event_time(second_id.millis())
    );
    assert_eq!(
        projection.state().issue(uid).unwrap().unconfirmed(),
        expected
    );

    let (encoded, _) = projection.encode(0);
    let decoded = Projection::decode(encoded.clone()).unwrap();
    assert_eq!(decoded.state().issue(uid).unwrap().unconfirmed(), expected);
    let outline = decode_state(&encoded.state).unwrap();
    assert_eq!(outline.issue(uid).unwrap().unconfirmed(), expected);

    let mut file = TextFile::new();
    let back = read_back(&projection, &mut file, WriteBack::Encoded);
    assert_eq!(back.state().issue(uid).unwrap().unconfirmed(), expected);

    let mut restored = decoded;
    restored.state_mut().clear_unconfirmed();
    assert!(
        restored
            .state()
            .issue(uid)
            .unwrap()
            .unconfirmed()
            .is_empty()
    );
}

#[test]
fn clearing_empty_unconfirmed_set_leaves_clean_issues_untouched() {
    let mut clean = read_back(
        &super::project(super::journal_of(history(3, 12, HistoryKind::Valid))).unwrap(),
        &mut TextFile::new(),
        WriteBack::Encoded,
    );
    let clean_before: Vec<bool> = (0..clean.state().issues.len())
        .map(|at| clean.state().issues.changed(at))
        .collect();
    assert!(clean_before.iter().all(|changed| !changed));
    clean.state_mut().clear_unconfirmed();
    let clean_after: Vec<bool> = (0..clean.state().issues.len())
        .map(|at| clean.state().issues.changed(at))
        .collect();
    assert_eq!(
        clean_after, clean_before,
        "clearing empty unconfirmed set must not mark issues dirty"
    );
}

#[test]
fn codec_value_reader_enforces_nesting_and_shared_container_budgets() {
    use super::codec::{NESTING, Reader, Unreadable, Writer};
    use crate::json::{Object, Value};

    for prefix in [&[7, 1][..], &[8, 1, 1, b'k'][..]] {
        let mut ok = prefix.repeat(NESTING);
        ok.push(0);
        assert!(Reader::new(&ok).value().is_ok());

        let mut too_deep = prefix.repeat(NESTING + 1);
        too_deep.push(0);
        assert_eq!(Reader::new(&too_deep).value(), Err(Unreadable("nesting")));
    }

    let members: Object = (0..64).map(|n| (n.to_string(), Value::Null)).collect();
    let mut items = vec![Value::Null; 100];
    items[0] = Value::from(members);
    let value = Value::Array(items);
    let mut w = Writer::default();
    w.value(&value);
    let bytes = w.finish();
    assert_eq!(Reader::new(&bytes).value(), Ok(value));
    assert_eq!(
        Reader::new(&bytes[..130]).value(),
        Err(Unreadable("value container counts"))
    );
}

#[test]
fn stale_event_id_round_trips_without_changing_json_shape() {
    let uid = EventId::parse("01900002-0000-7000-8000-000000000002").unwrap();
    let stale_id = EventId::parse("01900005-0000-7000-8000-000000000005").unwrap();
    let win_id = EventId::parse("01900004-0000-7000-8000-000000000004").unwrap();
    let raw_a = concat!(
        r#"{"v":1,"id":"01900001-0000-7000-8000-000000000001","replica":"aa000001","deps":[],"actor":{"agent":"test"},"op":"init","issue":null,"data":{"prefix":"ex"}}"#,
        "\n",
        r#"{"v":1,"id":"01900002-0000-7000-8000-000000000002","replica":"aa000001","deps":["01900001-0000-7000-8000-000000000001"],"actor":{"agent":"test"},"op":"create","issue":"01900002-0000-7000-8000-000000000002","data":{"key":"ex-1","fields":{"title":"One"}}}"#,
        "\n",
        r#"{"v":1,"id":"01900003-0000-7000-8000-000000000003","replica":"aa000001","deps":["01900002-0000-7000-8000-000000000002"],"actor":{"agent":"test","thread":"a"},"op":"claim","issue":"01900002-0000-7000-8000-000000000002","data":{"mode":"online","generation":1}}"#,
        "\n",
        r#"{"v":1,"id":"01900005-0000-7000-8000-000000000005","replica":"aa000001","deps":["01900003-0000-7000-8000-000000000003"],"actor":{"agent":"test","thread":"a"},"op":"close","issue":"01900002-0000-7000-8000-000000000002","data":{"claim":"01900003-0000-7000-8000-000000000003","reason":"late"}}"#,
        "\n",
    );
    let raw_b = concat!(
        r#"{"v":1,"id":"01900004-0000-7000-8000-000000000004","replica":"bb000002","deps":["01900003-0000-7000-8000-000000000003"],"actor":{"agent":"test","thread":"b"},"op":"claim","issue":"01900002-0000-7000-8000-000000000002","data":{"mode":"online","generation":2,"takeover":"01900003-0000-7000-8000-000000000003","reason":"peer"}}"#,
        "\n",
    );
    let mut j = crate::journal::Journal::new();
    j.add_segment(raw_a.as_bytes(), "aa000001", "test-a");
    j.add_segment(raw_b.as_bytes(), "bb000002", "test-b");
    let invalid = j.settled_view().invalid();
    assert!(invalid.is_empty(), "{invalid:?}");
    let projection = super::project(j).unwrap();
    let mut file = TextFile::new();
    let back = read_back(&projection, &mut file, WriteBack::Encoded);
    let mut decoded_state = back.into_state();
    read_in(&mut decoded_state, &file, Some(vec![uid]));
    let hydrated = decoded_state.issue(uid).unwrap().hydrated().unwrap();
    assert!(hydrated.is_stale(stale_id));
    assert!(!hydrated.is_stale(win_id));
    let json_stale = hydrated.stale()[0].clone().into_value();
    assert!(
        !json_stale.contains_key("event"),
        "Format 1 JSON output for stale must omit internal event id: {json_stale:?}"
    );
}
