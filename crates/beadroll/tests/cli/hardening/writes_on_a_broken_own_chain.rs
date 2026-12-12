use beadroll_core::json::write;
use beadroll_test_support::{Json, Machine, code, parse_json, tail};

use crate::fixtures::{COMPACT_ASCII, first_own_segment};

fn forked(event: &mut Json) {
    let Json::Object(members) = event else {
        panic!("an event is an object: {event:?}");
    };
    let id = members["id"].as_str().expect("an event's id");
    let id = format!("{}0123456789ab", &id[..id.len().saturating_sub(12)]);
    members.insert("id".into(), Json::from(id.as_str()));
    members.insert("issue".into(), Json::from(id));
    members.insert("deps".into(), Json::Array(Vec::new()));
    let Some(Json::Object(data)) = members.get_mut("data") else {
        panic!("a create event has data");
    };
    data.insert("key".into(), Json::from("cb-forked"));
}

#[test]
fn create_on_a_broken_own_chain_is_a_structured_error_and_writes_nothing() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "cb"]);
    let created = a.bead(["create", "before the break"]).expect("a result");
    let key = created["id"].as_str().expect("an id");
    let segment = first_own_segment(&a);
    let text = std::fs::read_to_string(&segment).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut bad = parse_json(lines.last().expect("an event")).unwrap();
    forked(&mut bad);
    lines.push(write(&bad, COMPACT_ASCII).unwrap());
    std::fs::write(&segment, lines.join("\n") + "\n").unwrap();
    let before = std::fs::read_to_string(&segment).unwrap();
    let proc = a.run(["create", "after the break", "--json"]);
    assert!(
        !proc.crashed(),
        "create on a broken own chain crashed:\n{}",
        tail(&proc.stderr, 400)
    );
    assert_eq!(proc.returncode(), 1, "{}", proc.stdout);
    assert_eq!(code(&proc), "JOURNAL_FORK");
    assert_eq!(
        std::fs::read_to_string(&segment).unwrap(),
        before,
        "an inert event was appended"
    );
    let title = a.run(["update", key, "--title", "renamed", "--json"]);
    assert_eq!(code(&title), "JOURNAL_FORK", "{}", title.stderr);
    assert_eq!(
        std::fs::read_to_string(&segment).unwrap(),
        before,
        "the update appended an inert event"
    );
    let shown = a.show(key);
    let shown = shown.get("title").expect("show's title");
    assert_ne!(
        (title.returncode(), shown),
        (0, &Json::from("before the break")),
        "update exited 0 and changed nothing"
    );
}
