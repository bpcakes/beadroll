use std::collections::BTreeSet;

use beadroll_core::json::{Format, write};
use beadroll_test_support::{Json, Machine, code, copy_tree, json, json_id, parse_json, segments};

use super::{TwoMachines, column, length, settle, two_machines};

fn uuid_version(text: &str) -> Option<u128> {
    let hex = text.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    assert_eq!(
        hex.len(),
        32,
        "badly formed hexadecimal UUID string: {text}"
    );
    let value = u128::from_str_radix(&hex, 16).unwrap_or_else(|error| panic!("{text}: {error}"));
    let rfc_4122 = (value >> 62) & 0b11 == 0b10;
    rfc_4122.then_some((value >> 76) & 0xf)
}

#[test]
fn every_event_carries_machine_agent_and_thread() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, x, .. } = two_machines(&sandbox);
    b.cmd(["comments", "add", &x, "from a claude session"])
        .agent("claude")
        .thread("0f0f0f0f-claude-session")
        .json();
    settle(&[&a, &b]);
    let rows = a.bead(["log", &x]).unwrap();
    let actors: Vec<(Json, Json)> = column(&rows, "agent")
        .into_iter()
        .zip(column(&rows, "thread"))
        .collect();
    let expected = [
        ("codex", "a-thread-0001"),
        ("claude", "0f0f0f0f-claude-session"),
    ]
    .map(|(agent, thread)| (Json::from(agent), Json::from(thread)));
    assert_eq!(actors, expected);
    let machines = column(&rows, "machine");
    let machines: BTreeSet<&str> = machines.iter().map(|m| m.as_str().unwrap()).collect();
    assert_eq!(machines.len(), 2, "{machines:?}");
    assert_eq!(a.show(&x)["origin"]["agent"].as_str(), Some("codex"));
    assert_eq!(length(&a.bead(["machines"]).unwrap()), 2);
    let event = rows[0]["event"].as_str().unwrap();
    assert_eq!(uuid_version(event), Some(7), "{event}");
}

#[test]
fn a_damaged_line_is_reported_not_fatal() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = json_id(&a.bead(["create", "survivor"]).unwrap());
    let segment = segments(&a.store()).remove(0);
    let text = std::fs::read_to_string(&segment).unwrap();
    let mut rows: Vec<&str> = text.lines().collect();
    rows.insert(1, "this is not json");
    std::fs::write(&segment, rows.join("\n") + "\n").unwrap();
    assert_eq!(a.show(&key)["title"].as_str(), Some("survivor"));
    assert_eq!(length(&a.bead(["info"]).unwrap()["integrity"]), 1);
    a.bead(["create", "still writable"]);
    assert_eq!(a.bead(["list"]).unwrap()["total"].as_i64(), Some(2));
}

#[test]
fn one_corrupt_event_does_not_stop_the_tracker() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, x, y, .. } = two_machines(&sandbox);
    let store = a.store();
    let mut events = Vec::new();
    for path in segments(&store) {
        let text = std::fs::read_to_string(path).unwrap();
        events.extend(text.lines().map(|row| parse_json(row).unwrap()));
    }
    let victim = events
        .iter()
        .find(|e| e["op"].as_str() == Some("create") && title(e).as_str() == Some("Issue X"))
        .expect("the event that created Issue X");
    let mut data = victim["data"].as_object().unwrap().clone();
    data.insert("fields".into(), json!({"title": "forged"}));
    let mut forged = victim.as_object().unwrap().clone();
    forged.insert("replica".into(), Json::from("ffffffff"));
    forged.insert("data".into(), Json::from(data));
    let folder = store.join("events").join("ffffffff");
    std::fs::create_dir(&folder).unwrap();
    let line = write(&Json::from(forged), Format::ASCII).unwrap() + "\n";
    std::fs::write(folder.join("000001.jsonl"), line).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(length(&info["integrity"]), 1, "{info:?}");
    assert_eq!(info["waiting_events"].as_i64(), Some(0));
    assert_eq!(a.show(&y)["title"].as_str(), Some("Issue Y"));
    assert_eq!(code(&a.run(["show", &x, "--json"])), "ISSUE_NOT_FOUND");
    a.bead(["create", "work continues"]);
    assert_eq!(a.ready().len(), 2);
}

fn title(event: &Json) -> &Json {
    let fields = event.get("data").and_then(|data| data.get("fields"));
    let title = fields.and_then(|fields| fields.get("title"));
    title.unwrap_or_else(|| panic!("no title in {event:?}"))
}

#[test]
fn a_copied_machine_identity_is_detected() {
    let sandbox = crate::sandbox();
    let TwoMachines { a, b, .. } = two_machines(&sandbox);
    let twin = Machine::new(&sandbox, "twin");
    copy_tree(a.home(), twin.home());
    a.bead(["create", "made on the original"]);
    twin.bead(["create", "made on the copy"]);
    a.bead(["sync"]);
    assert_eq!(code(&twin.run(["sync", "--json"])), "JOURNAL_FORK");
    b.bead(["sync"]);
    assert_eq!(b.bead(["list"]).unwrap()["total"].as_i64(), Some(3));
}
