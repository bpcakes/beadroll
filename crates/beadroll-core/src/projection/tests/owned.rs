use super::super::{Extended, Projection, project};
use super::awaiting::fnv;
use super::hostile::{HERE, base, event, id, journal, record};
use super::shown::{FIXTURES, fixture, replayed};
use super::{
    MACHINES, TextFile, World, WriteBack, equal, load, read_back, read_in, records, same, str_of,
    whole,
};
use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Format, Object, Value, write};
use crate::projection::Appended;
use crate::replay::replay;
use crate::state::{ClaimEnding, Ended, EndedClaim, LostClaim, Provisional, Stale, State, Texts};

pub(crate) fn answers(state: &State) -> String {
    let json = |value: Value| write(&value, Format::COMPACT).unwrap_or_default();
    let all = |items: Vec<Object>| json(Value::from(items));
    let details = state.details_of(state.issues());
    let mut out = String::new();
    for issue in state.issues() {
        let mut say = |what: &str, answer: String| {
            out.push_str(&format!("{}\t{what}\t{answer}\n", issue.key()));
        };
        let claim = (issue.claim()).map_or(Value::Null, |claim| Value::from(claim.to_value()));
        say("claim", json(claim));
        say(
            "generation",
            json(Value::Int(issue.claim_generation().clone())),
        );
        let ended = issue.claim_history().iter().map(EndedClaim::to_value);
        say("ended", all(ended.collect()));
        let offline = issue
            .provisional_claims()
            .iter()
            .cloned()
            .map(Provisional::into_value);
        say("offline", all(offline.collect()));
        let lost = issue.lost_claims().iter().map(LostClaim::to_value);
        say("lost", all(lost.collect()));
        let stale = issue.stale().iter().cloned().map(Stale::into_value);
        say("stale", all(stale.collect()));
        say(
            "show",
            json(Value::from(details.of(issue.hydrated().unwrap()))),
        );
    }
    for record in state.hydrated().unwrap().export_records() {
        out.push_str(&format!("export\t{}\n", json(Value::from(record))));
    }
    out
}

pub(super) fn read_alike(state: &State, original: &State, read: &[EventId]) {
    for was in original.issues() {
        let issue = state.issue(was.uid()).unwrap();
        let key = issue.key();
        assert_eq!(issue.claim(), was.claim(), "{key}");
        assert_eq!(issue.claim_generation(), was.claim_generation(), "{key}");
        assert_eq!(
            issue.provisional_claims(),
            was.provisional_claims(),
            "{key}"
        );
        assert_eq!(issue.last_ended(), was.last_ended(), "{key}");
        if read.contains(&issue.uid()) {
            assert_eq!(issue.claim_history(), was.claim_history(), "{key}");
            assert_eq!(issue.lost_claims(), was.lost_claims(), "{key}");
            assert_eq!(issue.stale(), was.stale(), "{key}");
        } else {
            let held =
                issue.claim_history().len() + issue.lost_claims().len() + issue.stale().len();
            assert_eq!(held, 0, "{key}: its ownership history is with its texts");
        }
    }
}

pub(crate) const BASIS: u64 = 0xcbf2_9ce4_8422_2325;

pub(crate) const DIFFERENTIAL: u64 = 0x16cd_968a_7f56_8d5e;
pub(crate) const FLAWED: u64 = 0x0899_3510_51c2_bba0;
pub(crate) const DELIVERED: u64 = 0x2ebf_68f0_c45e_92b5;
pub(crate) const DELIVERED_FLAWED: u64 = 0x270a_9de5_4078_59a5;
const OWNED: u64 = 0x1bc3_8786_07b0_a14a;

const ANSWERED: [(&str, &str, &str); 3] = [
    (
        "golden",
        FIXTURES[0].1,
        include_str!("owned/golden.answers"),
    ),
    ("fleet", FIXTURES[1].1, include_str!("owned/fleet.answers")),
    (
        "ownership",
        include_str!("owned/ownership.journal"),
        include_str!("owned/ownership.answers"),
    ),
];

fn alike(name: &str, got: &str, expected: &str) {
    if got == expected {
        return;
    }
    let at = (got.lines().zip(expected.lines()))
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| got.lines().count().min(expected.lines().count()));
    panic!(
        "{name} answers otherwise at line {}:\n  answered: {:?}\n  pinned:   {:?}",
        at + 1,
        got.lines().nth(at),
        expected.lines().nth(at)
    );
}

fn read_whole(journal: Journal) -> State {
    let mut file = TextFile::new();
    let read = read_back(&project(journal).unwrap(), &mut file, WriteBack::Encoded);
    whole(&read, &file).into_state()
}

#[test]
fn every_issue_of_the_stores_bead_built_answers_of_its_ownership_what_it_did() {
    for (name, journal, expected) in ANSWERED {
        let state = replay(fixture(journal)).unwrap();
        alike(name, &answers(&state), expected);
        alike(name, &answers(&read_whole(fixture(journal))), expected);
    }
    let state = replay(fixture(ANSWERED[2].1)).unwrap();
    let mut ended: Vec<&str> = state
        .issues()
        .flat_map(|issue| issue.claim_history())
        .map(|e| e.how.as_str())
        .collect();
    ended.sort_unstable();
    ended.dedup();
    assert_eq!(ended, ["close", "release", "reopen", "takeover"]);
    let stale: Vec<&str> = state
        .issues()
        .flat_map(|issue| issue.stale())
        .map(|s| s.op.as_str())
        .collect();
    assert_eq!(stale, ["close", "release"]);
    assert_eq!(
        state
            .issues()
            .map(|issue| issue.lost_claims().len())
            .sum::<usize>(),
        1
    );
    assert_eq!(
        state
            .issues()
            .map(|issue| issue.provisional_claims().len())
            .sum::<usize>(),
        1
    );
}

#[test]
fn an_event_that_can_add_to_an_issues_history_waits_for_its_texts_and_has_them_written_again() {
    let mut records = base();
    let mut online = Object::new();
    online.insert("mode".into(), Value::from("online"));
    records.push(record(
        event(4, HERE, &[3], "claim", 2, online.clone()),
        HERE,
        JournalOrder::Sequenced,
    ));
    let mut naming = Object::new();
    naming.insert("claim".into(), Value::from(id(4)));
    records.push(record(
        event(5, HERE, &[4], "release", 2, naming.clone()),
        HERE,
        JournalOrder::Sequenced,
    ));
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    let read = Projection::decode(encoded.clone()).unwrap();
    let uid = EventId::parse(&id(2)).unwrap();
    let issue = read.state().issue(uid).unwrap();
    assert!(issue.claim_history().is_empty());
    let ended = issue.last_ended().map(|ended| ended.how);
    assert_eq!(ended, Some(ClaimEnding::Release));
    let mut closing = naming.clone();
    closing.insert("reason".into(), Value::from("done"));
    for (op, data, adds) in [
        ("claim", online, false),
        ("reopen", Object::new(), false),
        ("release", naming, true),
        ("close", closing, true),
        ("delete", Object::new(), true),
    ] {
        let batch = vec![record(
            event(6, HERE, &[5], op, 2, data),
            HERE,
            JournalOrder::Sequenced,
        )];
        let appended = Appended::from(batch.clone());
        let declined = read.clone().extend(appended.clone()).unwrap();
        assert!(matches!(declined, Extended::Replay), "{op}");
        let mut texts = read.clone();
        let file = encoded.texts.clone();
        let about = texts.about(&appended);
        assert_eq!(about, [uid], "{op}");
        read_in(texts.state_mut(), &file, Some(about));
        let Extended::Applied(extended) = texts.extend(appended).unwrap() else {
            panic!("{op}: its texts were read in");
        };
        let mut all = records.clone();
        all.extend(batch);
        assert!(same(extended.state(), &replayed(&all)), "{op}");
        let issue = extended.state().issue(uid).unwrap();
        assert_eq!(matches!(issue.texts(), Texts::Here), adds, "{op}");
        for back in WriteBack::EVERY {
            read_back(&extended, &mut file.clone(), back);
        }
    }
}

#[test]
fn texts_ending_another_claim_than_the_issues_are_never_read_in() {
    let mut records = base();
    let mut online = Object::new();
    online.insert("mode".into(), Value::from("online"));
    records.push(record(
        event(4, HERE, &[3], "claim", 2, online),
        HERE,
        JournalOrder::Sequenced,
    ));
    let mut naming = Object::new();
    naming.insert("claim".into(), Value::from(id(4)));
    records.push(record(
        event(5, HERE, &[4], "release", 2, naming),
        HERE,
        JournalOrder::Sequenced,
    ));
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    let state = Projection::decode(encoded.clone()).unwrap().state().clone();
    let uid = EventId::parse(&id(2)).unwrap();
    let [(_, place)] = state.wanted_texts([uid])[..] else {
        panic!("its texts are there");
    };
    let bytes = &encoded.texts[usize::try_from(place.at).unwrap()..][..place.len as usize];
    let by = state.issue(uid).unwrap().last_ended().unwrap().by;
    for ended in [
        Some(Ended {
            by: "someone else".into(),
            how: ClaimEnding::Release,
        }),
        Some(Ended {
            by,
            how: ClaimEnding::Close,
        }),
        None,
    ] {
        let mut changed = state.clone();
        let Texts::There(stored) = &mut changed.issues.get_mut(&uid).unwrap().texts else {
            panic!("its texts are there");
        };
        stored.ended = ended.clone();
        assert!(changed.read_texts(uid, place, bytes).is_err(), "{ended:?}");
        let issue = changed.issue(uid).unwrap();
        assert!(!issue.texts().here(), "nothing read in");
        assert!(issue.claim_history().is_empty(), "{ended:?}");
    }
    let mut whole = state;
    whole.read_texts(uid, place, bytes).unwrap();
    assert_eq!(whole.issue(uid).unwrap().claim_history().len(), 1);
}

#[derive(Debug, Default)]
pub(super) struct Seen {
    ended: std::collections::BTreeMap<ClaimEnding, usize>,
    reasons: usize,
    lost: usize,
    stale: std::collections::BTreeMap<String, usize>,
    offline: usize,
    settled: usize,
    pub(super) appended: usize,
}

impl Seen {
    pub(super) fn more_than(&self, n: usize) -> bool {
        let every = |counts: &std::collections::BTreeMap<String, usize>, kinds: &[&str]| {
            (kinds.iter()).all(|kind| counts.iter().any(|(k, c)| k == kind && *c > n))
        };
        ClaimEnding::ALL
            .iter()
            .all(|how| self.ended.get(how).is_some_and(|count| *count > n))
            && every(&self.stale, &["close", "delete", "release"])
            && [
                self.reasons,
                self.lost,
                self.offline,
                self.settled,
                self.appended,
            ]
            .iter()
            .all(|count| *count > n)
    }

    pub(super) fn count(&mut self, world: &World, state: &State) {
        for issue in state.issues() {
            for ended in issue.claim_history() {
                *self.ended.entry(ended.how).or_default() += 1;
                self.reasons +=
                    usize::from(ended.how == ClaimEnding::Takeover && ended.reason.is_some());
            }
            self.lost += issue.lost_claims().len();
            for stale in issue.stale() {
                *self.stale.entry(stale.op.as_str().to_owned()).or_default() += 1;
            }
            self.offline += issue.provisional_claims().len();
        }
        let writer = |value: &Value| {
            let thread = value.get("actor").and_then(|actor| actor.get("thread"));
            (
                str_of(value.get("replica")),
                str_of(thread),
                str_of(value.get("issue")),
            )
        };
        for (at, written) in world.events.iter().enumerate() {
            let data = written.value.get("data");
            let mode = data
                .and_then(|data| data.get("mode"))
                .and_then(Value::as_str);
            if mode != Some("offline") {
                continue;
            }
            let by = writer(&written.value);
            self.settled += usize::from(world.events[at + 1..].iter().any(|later| {
                let op = later.value.get("op").and_then(Value::as_str);
                let mode = (later.value.get("data"))
                    .and_then(|data| data.get("mode"))
                    .and_then(Value::as_str);
                writer(&later.value) == by
                    && (op == Some("release") || (op == Some("claim") && mode == Some("online")))
            }));
        }
    }
}

pub(super) fn histories(state: &State, uids: &[EventId]) -> Vec<(EventId, usize)> {
    (uids.iter())
        .filter_map(|uid| state.issue(*uid))
        .map(|issue| {
            let long =
                issue.claim_history().len() + issue.lost_claims().len() + issue.stale().len();
            (issue.uid(), long)
        })
        .collect()
}

pub(super) fn added(before: &[(EventId, usize)], after: &State) -> bool {
    let uids: Vec<EventId> = before.iter().map(|(uid, _)| *uid).collect();
    let after = histories(after, &uids);
    (before.iter().zip(&after)).any(|((_, was), (_, now))| *was > 0 && now > was)
}

const SEEDS: u64 = 24;
const BATCHES: usize = 50;

#[test]
fn a_world_heavy_in_ownership_answers_what_it_did_replayed_extended_and_read_back() {
    let (mut digest, mut seen) = (BASIS, Seen::default());
    for seed in 0..SEEDS {
        let mut world = World::new(20_261_017 + seed);
        let mut data = Object::new();
        data.insert("prefix".into(), Value::from("pr"));
        world.write(0, "init", None, data);
        let mut held: Vec<usize> = vec![0];
        let first = project(load(&world, &held)).unwrap();
        let mut tracks = WriteBack::EVERY.map(|back| (first.clone(), TextFile::new(), back, false));
        for _ in 0..BATCHES {
            let batch = next_batch(&mut world);
            let reading_back = world.rng.chance(50);
            held.extend(&batch);
            let full = project(load(&world, &held)).unwrap();
            let records = Appended::from(records(&world, &batch));
            for (projection, file, back, read) in &mut tracks {
                if reading_back {
                    *projection = read_back(projection, file, *back);
                    *read = true;
                }
                let about = projection.about(&records);
                read_in(projection.state_mut(), file, Some(about.clone()));
                let before = histories(projection.state(), &about);
                *projection = match projection.clone().extend(records.clone()).unwrap() {
                    Extended::Applied(extended) => {
                        assert!(
                            equal(&whole(&extended, file), &full),
                            "seed {seed}, {back:?}"
                        );
                        let counted = *back == WriteBack::Encoded;
                        let added = added(&before, extended.state());
                        seen.appended += usize::from(counted && *read && added);
                        *extended
                    }
                    Extended::Replay => {
                        *read = false;
                        full.clone()
                    }
                };
            }
        }
        let state = replay(load(&world, &held)).unwrap();
        let said = answers(&state);
        for (projection, file, back, _) in &mut tracks {
            let read = whole(&read_back(projection, file, *back), file);
            alike(
                &format!("seed {seed} read back, {back:?}"),
                &answers(read.state()),
                &said,
            );
        }
        digest = fnv(digest, said.as_bytes());
        seen.count(&world, &state);
    }
    assert!(seen.more_than(50), "{seen:?}");
    assert_eq!(digest, OWNED, "{digest:#x}");
}

fn next_batch(world: &mut World) -> Vec<usize> {
    loop {
        let m = world.rng.below(MACHINES.len());
        if m == 0 && world.rng.chance(60) {
            let before = world.events.len();
            for _ in 0..1 + world.rng.below(3) {
                act(world, 0);
            }
            return (before..world.events.len()).collect();
        }
        if m == 0 {
            return world.sync(0);
        }
        if world.rng.chance(15) {
            world.race();
            continue;
        }
        if world.rng.chance(70) {
            world.sync(m);
        }
        for _ in 0..1 + world.rng.below(3) {
            act(world, m);
        }
        world.sync(m);
    }
}

fn act(world: &mut World, m: usize) {
    let (issues, _) = world.issues(m);
    let roll = world.rng.below(100);
    let issue = world.rng.pick(&issues).cloned();
    let Some(issue) = issue.filter(|_| roll >= 10) else {
        let mut fields = Object::new();
        fields.insert("title".into(), Value::from(format!("t{roll}")));
        fields.insert("status".into(), Value::from("open"));
        let mut data = Object::new();
        let key = ["a1", "b2", "c3", "d4", "e5", "f6"][world.rng.below(6)];
        data.insert("key".into(), Value::from(format!("pr-{key}")));
        data.insert("fields".into(), Value::from(fields));
        world.write(m, "create", None, data);
        return;
    };
    let mut data = Object::new();
    match roll {
        10..=15 => {
            data.insert("text".into(), Value::from(format!("c{roll}")));
            world.write(m, "comment", Some(issue), data);
        }
        16..=19 => {
            let mut fields = Object::new();
            fields.insert("description".into(), Value::from(format!("d{roll}")));
            data.insert("fields".into(), Value::from(fields));
            world.write(m, "set", Some(issue), data);
        }
        _ => world.own(m, issue),
    }
}

struct Known {
    id: String,
    machine: usize,
    thread: String,
}

impl World {
    fn claims_on(&self, m: usize, issue: &str) -> Vec<Known> {
        (self.machines[m].known.iter())
            .filter_map(|at| {
                let written = &self.events[*at];
                let value = &written.value;
                let claim = value.get("op").and_then(Value::as_str) == Some("claim");
                (claim && str_of(value.get("issue")) == issue).then(|| Known {
                    id: self.id_of(*at),
                    machine: written.machine,
                    thread: str_of(value.get("actor").and_then(|actor| actor.get("thread"))),
                })
            })
            .collect()
    }

    pub(super) fn own(&mut self, m: usize, issue: String) {
        let known = self.claims_on(m, &issue);
        let mine: Vec<&Known> = known.iter().filter(|known| known.machine == m).collect();
        let roll = self.rng.below(100);
        let ended = self
            .rng
            .pick(&mine)
            .map(|own| (own.id.clone(), own.thread.clone()));
        let taken = self.rng.pick(&known).map(|other| other.id.clone());
        let mut data = Object::new();
        let (op, thread) = match roll {
            0..=21 => {
                data.insert("mode".into(), Value::from("online"));
                ("claim", None)
            }
            22..=33 => {
                data.insert("mode".into(), Value::from("offline"));
                ("claim", None)
            }
            34..=43 => {
                data.insert("mode".into(), Value::from("online"));
                if let Some(taken) = taken {
                    data.insert("takeover".into(), Value::from(taken));
                    let reason = ["gone", "stale", "handed over"][roll % 3];
                    data.insert("reason".into(), Value::from(reason));
                }
                ("claim", None)
            }
            44..=85 => {
                let op = match roll {
                    44..=61 => "release",
                    62..=79 => "close",
                    _ => "delete",
                };
                if op != "release" {
                    data.insert("reason".into(), Value::from("done"));
                } else if roll.is_multiple_of(2) {
                    data.insert("reason".into(), Value::from("for now"));
                }
                match ended.filter(|_| op == "release" || !roll.is_multiple_of(3)) {
                    Some((claim, thread)) => {
                        data.insert("claim".into(), Value::from(claim));
                        (op, Some(thread))
                    }
                    None => (op, None),
                }
            }
            _ => ("reopen", None),
        };
        self.write_as(m, thread.as_deref(), op, Some(issue), data);
    }

    pub(super) fn race(&mut self) {
        let (one, _) = self.issues(1);
        let (two, _) = self.issues(2);
        let both: Vec<String> = one
            .into_iter()
            .filter(|issue| two.contains(issue))
            .collect();
        let Some(issue) = self.rng.pick(&both).cloned() else {
            return;
        };
        for m in [1, 2] {
            let mut data = Object::new();
            data.insert("mode".into(), Value::from("online"));
            self.write(m, "claim", Some(issue.clone()), data);
        }
        self.sync(1);
        self.sync(2);
    }
}

#[test]
fn claim_endings_round_trip_in_declaration_order_and_reject_unknown_ordinals() {
    use super::super::codec::{Reader, Unreadable, Writer};
    use super::super::state_codec::{read_how, write_how};

    let expected = [
        (ClaimEnding::Takeover, 0, "takeover"),
        (ClaimEnding::Release, 1, "release"),
        (ClaimEnding::Close, 2, "close"),
        (ClaimEnding::Reopen, 3, "reopen"),
        (ClaimEnding::Delete, 4, "delete"),
    ];
    for (how, ordinal, name) in expected {
        assert_eq!(ClaimEnding::ALL[ordinal], how);
        assert_eq!(how.as_str(), name);
        assert_eq!(how.to_string(), name);
        let mut w = Writer::default();
        write_how(&mut w, how);
        let bytes = w.finish();
        assert_eq!(bytes, [ordinal as u8]);
        let mut r = Reader::new(&bytes);
        assert_eq!(read_how(&mut r), Ok(how));
        r.done().unwrap();
    }
    let mut w = Writer::default();
    w.count(ClaimEnding::ALL.len());
    let bytes = w.finish();
    let mut r = Reader::new(&bytes);
    assert_eq!(read_how(&mut r), Err(Unreadable("an ending")));
}
