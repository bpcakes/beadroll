use beadroll_test_support::events::Event;
use beadroll_test_support::{Gate, Machine, Run, Sandbox, beside, json, parse_json};

use super::{workspace_dir, write_segment};

pub(crate) const NO_PUBLISH: &str =
    "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip";

pub(crate) fn fetch_without_publishing(machine: &Machine) {
    let sync = machine.cmd(["sync", "--json"]).failpoints(NO_PUBLISH).run();
    assert_eq!(sync.returncode(), 1, "{}", sync.stdout);
}

pub(crate) fn during_sibling_sync(sandbox: &Sandbox, machine: &Machine, args: &[&str]) -> Run {
    let gate = Gate::new(sandbox, "sibling-merge");
    let failpoint = format!("fetch.fetched@nth(1)={};{NO_PUBLISH}", gate.action());
    let (run, met) = beside(
        || machine.cmd(args).failpoints(&failpoint).run(),
        |finished| gate.meet(finished, || fetch_without_publishing(machine)),
    );
    assert!(met.is_some(), "{args:?} never reached fetch.fetched gate");
    run.assert_ok();
    run
}

fn first_event_id(machine: &Machine, replica: &str) -> String {
    let path = workspace_dir(machine)
        .join("events")
        .join(replica)
        .join("000001.jsonl");
    let text = std::fs::read_to_string(path).expect("read segment");
    let first = text.lines().next().expect("first event line");
    parse_json(first).expect("event JSON")["id"]
        .as_str()
        .expect("event id")
        .to_owned()
}

pub(crate) fn publish_key_collision(local: &Machine, peer: &Machine, key: &str) -> String {
    let uid = local.show(key)["uid"].as_str().unwrap().to_owned();
    let init_id = first_event_id(peer, &local.id());
    let create = Event::new("01900000-0000-7000-8000-000000000088", "create")
        .replica("c1c2c3d4")
        .deps(&[init_id])
        .actor(json!({"agent": "codex"}))
        .data(json!({
            "key": key,
            "fields": {"title": "Earlier owner", "issue_type": "task", "priority": 2, "status": "open"}
        }))
        .json();
    write_segment(&workspace_dir(peer), "c1c2c3d4", &[create]);
    peer.bead(["sync"]).unwrap();
    uid
}

pub(crate) fn renumbered_key(machine: &Machine, uid: &str, old: &str) -> String {
    let key = machine.bead(["show", uid, "--by-uid"]).unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(key, old, "key collision must renumber the original issue");
    key
}

pub(crate) fn publish_losing_close(local: &Machine, peer: &Machine, key: &str, owner: &str) {
    let shown = local.show(key);
    let uid = shown["uid"].as_str().unwrap();
    let claim_id = shown["claim"]["id"].as_str().unwrap();
    let close = Event::new("01ff0000-0000-7000-8000-000000000019", "close")
        .replica("d1d2d3d4")
        .deps(&[claim_id])
        .actor(json!({"name": owner}))
        .issue(uid)
        .data(json!({"claim": claim_id, "reason": "peer later"}))
        .json();
    write_segment(&workspace_dir(peer), "d1d2d3d4", &[close]);
    peer.bead(["sync"]).unwrap();
}
