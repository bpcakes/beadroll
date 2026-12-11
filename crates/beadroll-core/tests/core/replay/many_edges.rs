use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::Object;
use beadroll_core::projection::{Extended, Projection, Record, decode_state, project};
use beadroll_core::replay::replay;
use beadroll_core::state::{Edge, HydratedIssue, Issue, State};
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::{Json, json};

const NAMED: usize = 12;

const REFERENCES: usize = 12;

fn kind(n: usize) -> &'static str {
    if n.is_multiple_of(2) {
        "related"
    } else {
        "blocks"
    }
}

#[derive(Default)]
struct History(Vec<Json>);

impl History {
    fn add(&mut self, op: &str, issue: Option<&str>, data: Json) -> String {
        let n = self.0.len() as u64 + 1;
        let me = id(n);
        let mut event = Event::new(&me, op).data(data);
        if n > 1 {
            event = event.deps(&[&id(n - 1)]);
        }
        if let Some(issue) = issue {
            event = event.issue(issue);
        }
        self.0.push(event.json());
        me
    }

    fn create(&mut self, key: &str, dangling: Vec<Json>) -> String {
        let mut data = Object::new();
        data.insert("key".into(), Json::from(key));
        data.insert("fields".into(), json!({"title": key}));
        if !dangling.is_empty() {
            data.insert("imported".into(), Json::from(true));
            data.insert("dangling".into(), Json::Array(dangling));
        }
        self.add("create", None, Json::from(data))
    }

    fn journal(&self, held: usize) -> Journal {
        let mut journal = Journal::new();
        for event in &self.0[..held] {
            journal.add(event.clone(), "a", "", JournalOrder::Sequenced);
        }
        journal
    }

    fn after(&self, held: usize) -> Vec<Record> {
        (self.0[held..].iter())
            .map(|value| Record {
                value: value.clone(),
                replica: "a".into(),
                origin: String::new(),
                order: JournalOrder::Sequenced,
            })
            .collect()
    }
}

fn history() -> (History, String) {
    let mut history = History::default();
    history.add("init", None, json!({"prefix": "ex"}));
    let mut uids = Vec::new();
    for n in 1..=NAMED {
        uids.push(history.create(&format!("ex-{n}"), Vec::new()));
    }
    let dependency = |n: usize| {
        let metadata = format!("{{\"n\":{n}}}");
        json!({"depends_on_id": (format!("ex-{n}")), "type": (kind(n)), "created_by": "importer",
               "metadata": (metadata)})
    };
    let mut named: Vec<Json> = (1..=2 * NAMED).map(dependency).collect();
    named.push(json!({"depends_on_id": "ex-never", "type": "blocks"}));
    let hub = history.create("ex-hub", named);
    for n in NAMED + 1..=2 * NAMED {
        uids.push(history.create(&format!("ex-{n}"), Vec::new()));
    }
    let add = |history: &mut History, to: &str, kind: Option<&str>, note: usize| {
        let mut data = Object::new();
        data.insert("to".into(), Json::from(to));
        data.insert("meta".into(), json!({"note": (format!("added {note}"))}));
        if let Some(kind) = kind {
            data.insert("type".into(), Json::from(kind));
        }
        history.add("dep_add", Some(&hub), Json::from(data));
    };
    for (n, uid) in uids.iter().enumerate().take(6) {
        add(&mut history, uid, Some("waits-for"), n);
    }
    for (n, uid) in uids.iter().enumerate().skip(NAMED).take(6) {
        add(&mut history, uid, Some(kind(n + 1)), n);
    }
    for n in 0..REFERENCES {
        add(&mut history, &format!("jira:OPS-{n}"), None, 100 + n);
    }
    let remove = |history: &mut History, data: Json| {
        history.add("dep_remove", Some(&hub), data);
    };
    remove(&mut history, json!({"to": (uids[0].as_str())}));
    remove(
        &mut history,
        json!({"to": (uids[1].as_str()), "type": "waits-for"}),
    );
    remove(&mut history, json!({"key": "ex-3"}));
    remove(&mut history, json!({"to": "jira:OPS-0"}));
    remove(&mut history, json!({"key": "ex-never", "type": "blocks"}));
    add(&mut history, &uids[0], Some("blocks"), 200);
    add(&mut history, "jira:OPS-0", Some("related"), 201);
    (history, hub)
}

fn hub<'a>(state: &'a State, uid: &str) -> HydratedIssue<'a> {
    state
        .issue(EventId::parse(uid).unwrap())
        .unwrap()
        .hydrated()
        .unwrap()
}

fn tag_ids(issue: &Issue) -> Vec<(&Edge, Vec<EventId>)> {
    issue
        .deps()
        .tag_ids()
        .map(|(edge, ids)| (edge, ids.iter().copied().collect()))
        .collect()
}

fn edges(state: &State, uid: &str) -> (Vec<String>, Vec<usize>) {
    let issue = hub(state, uid);
    let edges = (issue.deps().keys())
        .map(|edge| format!("{} {}", state.target_key(edge.to()), edge.kind()))
        .collect();
    let tags = issue
        .deps()
        .tag_ids()
        .map(|(_, ids)| ids.iter().len())
        .collect();
    (edges, tags)
}

fn alike(state: &State, replayed: &State, uid: &str, what: &str) {
    assert_eq!(edges(state, uid), edges(replayed, uid), "{what}");
    assert_eq!(
        hub(state, uid).dep_tags(),
        hub(replayed, uid).dep_tags(),
        "{what}"
    );
    assert_eq!(
        state.hydrated().unwrap().export_records(),
        replayed.hydrated().unwrap().export_records(),
        "{what}"
    );
}

fn one_at_a_time(mut projection: Projection, records: Vec<Record>) -> Projection {
    for record in records {
        projection = match projection.prepare_extension(vec![record]).apply().unwrap() {
            Extended::Applied(extended) => *extended,
            Extended::Replay => panic!("a record of one machine's journal declined"),
        };
    }
    projection
}

fn read_back(projection: &Projection, file: &mut Vec<u8>) -> Projection {
    let (encoded, _) = projection.encode(file.len() as u64);
    file.extend_from_slice(&encoded.texts);
    let alone = decode_state(&encoded.state).unwrap();
    let mut decoded = Projection::decode(encoded).unwrap();
    let state = decoded.state_mut();
    for issue in state.issues() {
        let read = alone.issue(issue.uid()).unwrap();
        assert_eq!(tag_ids(read), tag_ids(issue));
    }
    for (uid, place) in state.all_wanted_texts() {
        let at = usize::try_from(place.at).unwrap();
        let bytes = &file[at..][..place.len as usize];
        state.read_texts(uid, place, bytes).unwrap();
    }
    decoded
}

#[test]
fn one_issue_given_many_edges_every_way_answers_alike_replayed_extended_and_read_back() {
    let (history, uid) = history();
    let replayed = replay(history.journal(history.0.len())).unwrap();
    assert!(hub(&replayed, &uid).dep_tags().indexed());
    let (shown, tags) = edges(&replayed, &uid);
    let mut expected: Vec<String> = vec!["ex-1 blocks".into()];
    expected.extend(
        (2..=NAMED)
            .filter(|n| *n != 3)
            .map(|n| format!("ex-{n} {}", kind(n))),
    );
    expected.extend((NAMED + 1..=2 * NAMED).map(|n| format!("ex-{n} {}", kind(n))));
    expected.extend((3..=6).map(|n| format!("ex-{n} waits-for")));
    expected.extend((1..REFERENCES).map(|n| format!("jira:OPS-{n} blocks")));
    expected.push("jira:OPS-0 related".into());
    assert_eq!(shown, expected, "the edges left, in the order first added");
    assert_eq!(tags.len(), 2 * NAMED + 6 + REFERENCES + 1);
    assert_eq!(tags[1], 1, "ex-2 kept its import");
    assert_eq!(tags[2], 0, "ex-3's import removed by its key");
    assert_eq!(&tags[NAMED..NAMED + 6], [2; 6], "imported and added");
    assert_eq!(tags[2 * NAMED], 0, "ex-1 waits-for removed");
    assert_eq!(tags[2 * NAMED + 6], 0, "jira:OPS-0 blocks removed");
    assert!(
        hub(&replayed, &uid).dangling().is_empty(),
        "ex-never removed"
    );
    let exported = (replayed.hydrated().unwrap().export_records().into_iter())
        .find(|record| record["id"].as_str() == Some("ex-hub"))
        .unwrap();
    let dependencies = exported["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), shown.len());
    assert!(
        (dependencies.iter()).any(|dep| dep["metadata"].as_str() == Some("{\"n\":5}")),
        "{dependencies:?}"
    );
    let creates = 1 + NAMED + 1 + NAMED;
    for held in [
        1,
        NAMED + 1,
        NAMED + 2,
        creates - 4,
        creates + 6,
        creates + 22,
        history.0.len() - 3,
    ] {
        let projection = project(history.journal(held)).unwrap();
        let what = format!("from event {held}");
        let extended = one_at_a_time(projection.clone(), history.after(held));
        alike(
            extended.state(),
            &replayed,
            &uid,
            &format!("{what}, a record at a time"),
        );
        let mut file = Vec::new();
        let records = history.after(held);
        let read = read_back(&projection, &mut file);
        let Extended::Applied(batch) = read.prepare_extension(records).apply().unwrap() else {
            panic!("{what}: one machine's records declined");
        };
        alike(
            batch.state(),
            &replayed,
            &uid,
            &format!("{what}, read back, in a batch"),
        );
        let records = history.after(held);
        let stepped = one_at_a_time(read_back(&projection, &mut file), records);
        alike(
            stepped.state(),
            &replayed,
            &uid,
            &format!("{what}, read back, a record at a time"),
        );
        let again = read_back(&stepped, &mut file);
        alike(
            again.state(),
            &replayed,
            &uid,
            &format!("{what}, read back again"),
        );
    }
}

fn added(edges: usize) -> (History, String) {
    let mut history = History::default();
    history.add("init", None, json!({"prefix": "ex"}));
    let hub = history.create("ex-hub", Vec::new());
    for n in 0..edges {
        let to = history.create(&format!("ex-{n}"), Vec::new());
        history.add("dep_add", Some(&hub), json!({"to": (to.as_str())}));
    }
    (history, hub)
}

#[test]
fn an_issues_edges_are_indexed_past_sixteen_and_read_back_ones_at_their_thirteenth_change() {
    for (edges, indexed) in [(16, false), (17, false), (18, true), (40, true)] {
        let (history, uid) = added(edges);
        let state = replay(history.journal(history.0.len())).unwrap();
        let issue = hub(&state, &uid);
        assert_eq!(issue.dep_tags().len(), edges);
        assert_eq!(issue.dep_tags().indexed(), indexed, "{edges} edges");
    }
    let (history, uid) = added(30);
    let held = history.0.len() - 2 * 13;
    let mut file = Vec::new();
    let mut read = read_back(&project(history.journal(held)).unwrap(), &mut file);
    assert!(!hub(read.state(), &uid).dep_tags().indexed(), "read back");
    let records = history.after(held);
    for (change, pair) in records.chunks(2).enumerate() {
        read = one_at_a_time(read, pair.to_vec());
        let indexed = hub(read.state(), &uid).dep_tags().indexed();
        assert_eq!(indexed, change == 12, "after change {}", change + 1);
    }
    let replayed = replay(history.journal(history.0.len())).unwrap();
    alike(
        read.state(),
        &replayed,
        &uid,
        "read back and changed thirteen times",
    );
}
