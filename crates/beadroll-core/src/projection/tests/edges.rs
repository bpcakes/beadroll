pub(super) mod drawn;

use super::super::{Extended, decode_state, project};
use super::TextFile;
use super::awaiting::fnv;
use super::shown::{FIXTURES as SHOWN, fixture};
use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Format, Object, Value, write};
use crate::projection::Appended;
use crate::projection::tests::HistoryKind;
use crate::query::{Edges, ReadyScope};
use crate::replay::replay;
use crate::state::{Issue, Meta, State};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerCoverage {
    Direct,
    EveryWay,
}

const ANSWERS: &str = include_str!("edges/answers");

const FIXTURES: [(&str, &str, &str); 3] = [
    ("golden", SHOWN[0].1, include_str!("edges/golden.answers")),
    ("fleet", SHOWN[1].1, include_str!("edges/fleet.answers")),
    (
        "kinds",
        include_str!("edges/kinds.journal"),
        include_str!("edges/kinds.answers"),
    ),
];

pub(super) fn shown(meta: &Meta) -> Value {
    meta.members()
        .map_or(Value::Null, |members| Value::from(members.clone()))
}

fn text(value: &Value) -> String {
    write(value, Format::COMPACT).expect("a value")
}

fn keys<'a>(issues: impl IntoIterator<Item = &'a Issue>) -> String {
    let keys: Vec<&str> = issues.into_iter().map(Issue::key).collect();
    keys.join(" ")
}

fn named(state: &State, uids: impl IntoIterator<Item = crate::id::EventId>) -> String {
    let keys: Vec<String> = (uids.into_iter())
        .map(|uid| {
            state
                .issue(uid)
                .map_or_else(|| uid.to_string(), |i| i.key().to_owned())
        })
        .collect();
    keys.join(" ")
}

pub(super) fn outline(state: &State) -> String {
    let mut out = String::new();
    let readiness = state.readiness();
    let lists = state.blocker_lists();
    for issue in state.issues() {
        out.push_str(&format!("{} {}\n", issue.uid(), issue.key()));
        for edge in issue.deps().keys() {
            let (to, kind) = (edge.to(), edge.kind());
            out.push_str(&format!("  dep {to} {kind}\n"));
        }
        for (edge, tags) in issue.deps().tag_ids() {
            let (to, kind) = (edge.to(), edge.kind());
            let ids: Vec<String> = tags.iter().map(ToString::to_string).collect();
            out.push_str(&format!("  tags {to} {kind} [{}]\n", ids.join(" ")));
        }
        let uid = issue.uid();
        out.push_str(&format!("  blocked {}\n", readiness.is_blocked(issue)));
        out.push_str(&format!("  listed {}\n", keys(lists.of(issue))));
        out.push_str(&format!(
            "  direct {}\n",
            keys(state.direct_blockers(issue))
        ));
        out.push_str(&format!("  parents {}\n", keys(state.parents_of(issue))));
        let children = state.children(uid).iter().copied();
        out.push_str(&format!("  children {}\n", named(state, children)));
        out.push_str(&format!("  waits {}\n", named(state, state.waits_for(uid))));
    }
    out.push_str(&format!("ready {}\n", keys(state.ready(ReadyScope::All))));
    for edges in [Edges::WaitsFor, Edges::Blocking] {
        out.push_str(&format!("cycles {edges:?} {:?}\n", state.cycles(edges)));
    }
    out
}

pub(super) fn metadata(state: &State) -> String {
    let mut out = String::new();
    for issue in state.issues() {
        for (edge, tags) in issue.hydrated().unwrap().dep_tags() {
            let (to, kind) = (edge.to(), edge.kind());
            for (id, meta) in tags.iter() {
                out.push_str(&format!(
                    "{} {to} {kind} {id} {}\n",
                    issue.key(),
                    text(&shown(meta))
                ));
            }
        }
    }
    out
}

pub(super) fn answers(state: &State) -> String {
    let mut out = outline(state);
    let details = state.details_of(state.issues());
    for issue in state.issues() {
        let issue = issue.hydrated().unwrap();
        out.push_str(&format!("{}\n", issue.key()));
        for (edge, meta) in issue.dep_tags().active() {
            let (to, kind) = (edge.to(), edge.kind());
            out.push_str(&format!("  meta {to} {kind} {}\n", text(&shown(meta))));
        }
        for (edge, tags) in issue.dep_tags() {
            let (to, kind) = (edge.to(), edge.kind());
            for (id, meta) in tags.iter() {
                out.push_str(&format!("  tag {to} {kind} {id} {}\n", text(&shown(meta))));
            }
        }
        let detail = Value::from(details.of(issue));
        out.push_str(&format!("  details {}\n", text(&detail)));
    }
    for record in state.hydrated().unwrap().export_records() {
        out.push_str(&format!("export {}\n", text(&Value::from(record))));
    }
    out
}

pub(super) fn every_way(state: &State) -> String {
    let mut out = answers(state);
    for issue in state.issues() {
        out.push_str(&format!("{}\n", issue.key()));
        out.push_str(&format!("  held {}\n", state.is_blocked(issue)));
        let uid = issue.uid();
        let beneath = state.descendants(uid);
        out.push_str(&format!("  beneath {}\n", named(state, beneath)));
        let leaf_up = state.subtrees_leaf_up(&[uid]);
        out.push_str(&format!("  leaf-up {}\n", named(state, leaf_up)));
        out.push_str(&format!(
            "  blockers {}\n",
            keys(state.open_blockers(issue))
        ));
        let detail = Value::from(state.detail(issue.hydrated().unwrap()));
        out.push_str(&format!("  detail {}\n", text(&detail)));
        let ready = state.ready(ReadyScope::Subtree(issue.uid()));
        out.push_str(&format!("  ready {}\n", keys(ready)));
        let reached: Vec<&str> = (state.issues().take(8))
            .filter(|other| state.reaches(issue.uid(), other.uid()))
            .map(Issue::key)
            .collect();
        out.push_str(&format!("  reaches {}\n", reached.join(" ")));
    }
    out
}

pub(super) const START: u64 = 0xcbf2_9ce4_8422_2325;

pub(super) fn fold(digest: u64, state: &State, last: AnswerCoverage) -> u64 {
    let answered = if last == AnswerCoverage::EveryWay {
        every_way(state)
    } else {
        answers(state)
    };
    fnv(digest, answered.as_bytes())
}

pub(super) fn pinned(shape: &str, digests: &[(u64, u64)]) {
    let now: Vec<String> = (digests.iter())
        .map(|(seed, digest)| format!("{shape} {seed} {digest:016x}"))
        .collect();
    let recorded: Vec<&str> = (ANSWERS.lines())
        .filter(|line| line.split(' ').next() == Some(shape))
        .collect();
    assert!(
        !now.is_empty() && now == recorded,
        "the {shape} histories answer otherwise than they did:\n{}",
        now.join("\n")
    );
}

fn delivered(history_kind: HistoryKind) -> Vec<(u64, u64)> {
    (0..crate::replay::tests::SEEDS)
        .map(|seed| {
            let records = super::history(
                20_261_016 + seed,
                crate::replay::tests::BATCHES,
                history_kind,
            );
            let state = replay(super::hostile::journal(&records)).unwrap();
            (seed, fold(START, &state, AnswerCoverage::EveryWay))
        })
        .collect()
}

#[test]
fn the_histories_replay_orders_answer_of_their_edges_what_they_did() {
    pinned("delivered", &delivered(HistoryKind::Valid));
    pinned("delivered-flawed", &delivered(HistoryKind::Flawed));
}

#[test]
fn the_stores_bead_built_answer_of_their_edges_what_they_did() {
    for (name, journal, recorded) in FIXTURES {
        let state = replay(fixture(journal)).unwrap();
        let now = every_way(&state);
        assert!(
            now == recorded,
            "{name} answers otherwise than it did:\n{now}"
        );
    }
}

fn printed(state: &State) -> String {
    let mut out = String::new();
    for record in state.hydrated().unwrap().export_records() {
        out.push_str(&format!("export {}\n", text(&Value::from(record))));
    }
    for issue in state.issues() {
        out.push_str(&format!(
            "show {}\n",
            text(&Value::from(state.detail(issue.hydrated().unwrap())))
        ));
    }
    out
}

#[test]
fn export_and_show_print_the_same_with_edges_metadata_read_from_the_texts_as_from_replay() {
    let mut journals: Vec<Journal> = FIXTURES
        .iter()
        .map(|(_, lines, _)| fixture(lines))
        .collect();
    for flawed in [false, true] {
        for seed in 0..crate::replay::tests::SEEDS {
            let records = super::history(
                20_261_016 + seed,
                crate::replay::tests::BATCHES,
                if flawed {
                    HistoryKind::Flawed
                } else {
                    HistoryKind::Valid
                },
            );
            journals.push(super::hostile::journal(&records));
        }
    }
    let mut additions = 0;
    for journal in journals {
        let replayed = replay(journal.clone()).unwrap();
        let (encoded, _) = project(journal).unwrap().encode(0);
        let file = encoded.texts;
        let mut state = decode_state(&encoded.state).unwrap();
        assert_eq!(outline(&state), outline(&replayed));
        for issue in state.issues() {
            assert_eq!(issue.hydrated().unwrap_err().issue, issue.uid());
            let tags = issue.dep_tags.values();
            assert!(
                tags.flat_map(|tags| tags.values())
                    .all(|meta| meta.members().is_none())
            );
        }
        for issue in replayed.issues().filter(|issue| !issue.deps().is_empty()) {
            let mut one = state.clone();
            super::read_in(&mut one, &file, Some(vec![issue.uid()]));
            let read = one.issue(issue.uid()).unwrap().hydrated().unwrap();
            let issue = issue.hydrated().unwrap();
            let shown = one.detail(read);
            assert_eq!(
                text(&Value::from(shown)),
                text(&replayed.detail(issue).into())
            );
            assert_eq!(read.dep_tags(), issue.dep_tags());
            additions += issue
                .dep_tags()
                .values()
                .map(|tags| tags.len())
                .sum::<usize>();
        }
        super::read_in(&mut state, &file, None);
        assert_eq!(printed(&state), printed(&replayed));
        assert_eq!(metadata(&state), metadata(&replayed));
    }
    assert!(additions > 300, "{additions} additions read in");
}

#[test]
fn a_create_of_an_awaited_key_extends_once_the_waiting_issues_texts_are_read_in() {
    use super::hostile::{HERE, event, id, record};
    let mut init = Object::new();
    init.insert("prefix".into(), Value::from("pr"));
    let create = |key: &str, dangling: Option<Value>| {
        let mut data = Object::new();
        data.insert("key".into(), Value::from(key));
        data.insert("fields".into(), Value::from(Object::new()));
        if let Some(dep) = dangling {
            data.insert("imported".into(), Value::from(true));
            data.insert("dangling".into(), Value::Array(vec![dep]));
        }
        data
    };
    let mut dep = Object::new();
    dep.insert("depends_on_id".into(), Value::from("pr-later"));
    dep.insert("type".into(), Value::from("tracks"));
    dep.insert("metadata".into(), Value::from("{\"why\":\"later\"}"));
    let held = vec![
        record(
            event(1, HERE, &[], "init", 1, init),
            HERE,
            JournalOrder::Sequenced,
        ),
        record(
            event(2, HERE, &[1], "create", 2, create("pr-x", Some(dep.into()))),
            HERE,
            JournalOrder::Sequenced,
        ),
    ];
    let batch = vec![record(
        event(3, HERE, &[2], "create", 3, create("pr-later", None)),
        HERE,
        JournalOrder::Sequenced,
    )];
    let mut file = TextFile::new();
    let stored = super::read_back(
        &project(super::hostile::journal(&held)).unwrap(),
        &mut file,
        super::WriteBack::Encoded,
    );
    let waiting = EventId::parse(&id(2)).unwrap();
    let appended = Appended::from(batch.clone());
    let about = stored.about(&appended);
    assert_eq!(about, [EventId::parse(&id(3)).unwrap(), waiting]);
    let declined = stored.clone().extend(appended.clone()).unwrap();
    assert!(matches!(declined, Extended::Replay));
    let mut reading = stored;
    super::read_in(reading.state_mut(), &file, Some(about));
    let Extended::Applied(extended) = reading.extend(appended).unwrap() else {
        panic!("declined with the waiting issue's texts read in");
    };
    let mut all = held;
    all.extend(batch);
    let replayed = replay(super::hostile::journal(&all)).unwrap();
    assert!(super::same(extended.state(), &replayed));
    let read = super::read_back(&extended, &mut file, super::WriteBack::Encoded);
    let mut state = read.into_state();
    super::read_in(&mut state, &file, None);
    assert_eq!(printed(&state), printed(&replayed));
    assert!(printed(&replayed).contains(r#""metadata":"{\"why\":\"later\"}""#));
}

#[test]
fn texts_whose_edges_differ_from_the_issues_are_never_read_in() {
    let (_, journal, _) = FIXTURES[2];
    let (encoded, _) = project(fixture(journal)).unwrap().encode(0);
    let state = decode_state(&encoded.state).unwrap();
    let file = encoded.texts;
    let edged = (state.issues())
        .find(|issue| issue.deps().tag_ids().any(|(_, ids)| ids.iter().len() == 1))
        .map(Issue::uid)
        .unwrap();
    let [(uid, place)] = state.wanted_texts([edged])[..] else {
        panic!("its texts are there");
    };
    let bytes = &file[usize::try_from(place.at).unwrap()..][..place.len as usize];
    let later = EventId::from_u128(u128::MAX);
    let changes: [fn(&mut crate::state::DepTags, EventId); 4] = [
        |edges, later| {
            let tags = edges.values_mut().find(|tags| tags.len() == 1).unwrap();
            *tags = crate::state::IdMap::of(later, Meta::default());
        },
        |edges, later| {
            let tags = edges.values_mut().find(|tags| !tags.is_empty()).unwrap();
            tags.insert(later, Meta::default());
        },
        |edges, _| {
            let tags = edges.values_mut().find(|tags| tags.len() == 1).unwrap();
            *tags = crate::state::IdMap::default();
        },
        |edges, later| {
            let edge = crate::state::Edge {
                to: crate::state::Target::Id(later),
                kind: "related".into(),
            };
            *edges.added(edge) = crate::state::IdMap::of(later, Meta::default());
        },
    ];
    for change in changes {
        let mut changed = state.clone();
        change(&mut changed.issues.get_mut(&uid).unwrap().dep_tags, later);
        assert!(changed.read_texts(uid, place, bytes).is_err());
        assert!(
            !changed.issue(uid).unwrap().texts().here(),
            "nothing read in"
        );
    }
    let mut whole = state;
    whole.read_texts(uid, place, bytes).unwrap();
}
