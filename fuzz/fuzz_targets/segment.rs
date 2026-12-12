#![no_main]

use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::event::event_problem;
use beadroll_core::import::read_records;
use beadroll_core::journal::{Journal, JournalOrder, read_attempt, read_segment};
use beadroll_core::json::{self, Format, Value};
use beadroll_core::projection::{Projection, project};
use beadroll_core::replay::replay;
use beadroll_fuzz::{MACHINE, answers, attempt_path, first_difference, segment_path};
use libfuzzer_sys::fuzz_target;

fn machine_of(record: &Value) -> &str {
    let named = record.get("replica").and_then(Value::as_str);
    named
        .filter(|m| !m.is_empty() && !m.contains('/'))
        .unwrap_or(MACHINE)
}

fn placed_by_order(records: &[Value]) -> bool {
    #[derive(Default)]
    struct Copies<'r> {
        contents: BTreeSet<String>,
        owned: BTreeSet<String>,
        journals: BTreeSet<&'r str>,
    }
    let mut copies: BTreeMap<&str, Copies<'_>> = BTreeMap::new();
    for record in records {
        let Some(id) = record.get("id").and_then(Value::as_str) else {
            continue;
        };
        let named = record.get("replica").and_then(Value::as_str);
        let own = event_problem(record).is_none() && named == Some(machine_of(record));
        let content = json::write(record, Format::CANONICAL).unwrap_or_default();
        let found = copies.entry(id).or_default();
        if own {
            found.owned.insert(content.clone());
        }
        found.contents.insert(content);
        found.journals.insert(machine_of(record));
    }
    (copies.values()).any(|c| c.contents.len() > 1 && c.owned.len() != 1 && c.journals.len() > 1)
}

fuzz_target!(|data: &[u8]| {
    let mut problems = Vec::new();
    let read = read_segment(data, &segment_path(1), Some(&mut problems));
    let attempt = read_attempt(data, &attempt_path(), Some(&mut problems));
    if !attempt.is_empty() {
        assert!(
            json::all_identical(&attempt, &read),
            "an attempt read otherwise"
        );
    }
    let lines = beadroll_fuzz::lines(&read);
    problems.clear();
    let again = read_segment(lines.as_bytes(), &segment_path(2), Some(&mut problems));
    assert!(
        problems.is_empty(),
        "lines bead wrote are reported: {problems:?}"
    );
    assert!(
        json::all_identical(&again, &read),
        "lines bead wrote read back otherwise"
    );

    let mut machines: Vec<(String, Vec<&Value>)> = Vec::new();
    for value in &read {
        let machine = machine_of(value);
        match machines.iter_mut().find(|(m, _)| m == machine) {
            Some((_, records)) => records.push(value),
            None => machines.push((machine.to_owned(), vec![value])),
        }
    }
    let journal = |machines: &[(String, Vec<&Value>)]| {
        let mut journal = Journal::new();
        for (machine, records) in machines {
            let origin = format!("events/{machine}/000001.jsonl");
            for record in records {
                journal.add((*record).clone(), machine, &origin, JournalOrder::Sequenced);
            }
        }
        for record in &attempt {
            journal.add(
                record.clone(),
                MACHINE,
                &attempt_path(),
                JournalOrder::Attempt,
            );
        }
        journal
    };
    let first = journal(&machines);
    let Ok(state) = replay(first.clone()) else {
        return;
    };
    let said = answers(&state);

    let mut typed = Journal::new();
    for (machine, records) in &machines {
        let segment = beadroll_fuzz::lines(records.iter().copied());
        let origin = format!("events/{machine}/000001.jsonl");
        typed.add_segment(segment.as_bytes(), machine, &origin);
    }
    let file = beadroll_fuzz::lines(&attempt);
    typed.add_attempt(file.as_bytes(), MACHINE, &attempt_path());
    let typed = replay(typed).expect("replay is alike read either way");
    if let Some(difference) = first_difference(&said, &answers(&typed)) {
        panic!("the journal read from the lines answers otherwise: {difference}");
    }

    if !placed_by_order(&read) {
        machines.reverse();
        let other = replay(journal(&machines)).expect("replay is alike in any order");
        if let Some(difference) = first_difference(&said, &answers(&other)) {
            panic!("the journals read in another order answer otherwise: {difference}");
        }
    }

    let export = beadroll_fuzz::lines(
        state
            .hydrated()
            .unwrap()
            .export_records()
            .into_iter()
            .map(Value::from),
    );
    if let Err(error) = read_records(&export, "export.jsonl") {
        panic!("bead's own export is refused: {error}");
    }

    let projection = project(first).expect("a projection is replay");
    let (encoded, _) = projection.encode(0);
    let mut decoded = Projection::decode(encoded.clone()).expect("a projection decodes");
    let state = decoded.state_mut();
    for (uid, place) in state.all_wanted_texts() {
        let at = usize::try_from(place.at).expect("a place in memory");
        let bytes = &encoded.texts[at..at + place.len as usize];
        state
            .read_texts(uid, place, bytes)
            .expect("texts read back");
    }
    if let Some(difference) = first_difference(&said, &answers(decoded.state())) {
        panic!("the projection decoded answers otherwise: {difference}");
    }
});
