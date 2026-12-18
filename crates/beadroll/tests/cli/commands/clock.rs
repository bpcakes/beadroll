use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, reported_code, sync_in_order};

use super::fixtures::{rust_machine as machine, set_stamps};

const BEHIND: &str = "clock@always=offset(-48h)";

const NEARLY_48_HOURS: i64 = 47 * 3600 * 1000;

#[test]
fn work_written_offline_months_ago_still_merges() {
    let (sandbox, away) = crate::this_build_tracker("clock-away");
    let key = away.create("shared");
    away.sync();
    let here = crate::this_build(&sandbox, "clock-here").synced();
    let old = away
        .cmd(["comments", "add", &key, "written months ago", "--offline"])
        .env("BEAD_FAILPOINTS", "clock@always=offset(-180d)")
        .run_json();
    old.assert_ok();
    here.bead(["update", &key, "--title", "kept working"]);
    here.bead(["create", "meanwhile"]);
    let synced = away.run_json(["sync"]);
    synced.assert_ok();
    here.sync();
    for machine in [&away, &here] {
        let shown = machine.show(&key);
        let texts = crate::fixtures::comment_texts(&shown);
        assert_eq!(texts, ["written months ago"], "{}", machine.name());
        let written = shown["comments"][0]["created_at"]
            .as_str()
            .expect("its time");
        let made = shown["created_at"].as_str().expect("the issue's time");
        assert!(written < made, "{written} is not before {made}");
        assert_eq!(shown["title"].as_str(), Some("kept working"));
        let info = machine.info();
        assert_eq!(
            info["integrity"],
            Json::Array(Vec::new()),
            "{}",
            machine.name()
        );
    }
}

#[test]
fn future_clock_create_is_a_structured_error() {
    let (_sandbox, machine) = crate::this_build_tracker("clock-future-create");
    let created = machine
        .cmd(["create", "future"])
        .env("BEAD_FAILPOINTS", "clock@always=at(4429000000000000000)")
        .run_json();
    assert!(!created.crashed(), "{}", created.stderr);
    assert_ne!(created.returncode(), 0, "{}", created.stdout);
    assert!(reported_code(&created).is_some(), "{}", created.stderr);
    crate::fixtures::assert_no_issues(&machine);
}

#[test]
fn clock_skew_does_not_override_causality() {
    let sandbox = crate::sandbox();
    let behind = |machine: &Machine, key: &str, title: &str| {
        let update = machine.cmd(["update", key, "--title", title, "--json"]);
        update.env("BEAD_FAILPOINTS", BEHIND).run()
    };
    let past = machine(&sandbox, "clock-past");
    let key = past.create("base");
    past.sync();
    let future = crate::this_build(&sandbox, "clock-future").synced();
    past.bead(["update", &key, "--title", "from-a"]);
    sync_in_order(&[&past, &future]);
    let updated = behind(&future, &key, "from-b-behind");
    updated.assert_ok();
    sync_in_order(&[&future, &past]);
    let shown = past.show(&key);
    assert_eq!(shown["title"].as_str(), Some("from-b-behind"));
    assert!(shown.get("conflicts").is_none(), "{shown:?}");
    let stamps = set_stamps(&past, &key);
    assert!(
        matches!(stamps[..], [seen, behind] if seen - behind > NEARLY_48_HOURS),
        "{stamps:?}"
    );

    let key2 = past.create("race");
    sync_in_order(&[&past, &future]);
    past.bead(["update", &key2, "--title", "alpha"]);
    let other = behind(&future, &key2, "beta");
    other.assert_ok();
    sync_in_order(&[&past, &future, &past]);
    let raced = past.show(&key2);
    let titles = raced.get("conflicts").and_then(|c| c.get("title"));
    let titles = titles.and_then(Json::as_array);
    let titles = titles.unwrap_or_else(|| panic!("no title conflict in {raced:?}"));
    let values: BTreeSet<&str> = titles
        .iter()
        .map(|item| item["value"].as_str().expect("a title"))
        .collect();
    assert_eq!(values, BTreeSet::from(["alpha", "beta"]));
    let stamps = set_stamps(&past, &key2);
    assert!(
        matches!(stamps[..], [one, two] if (one - two).abs() > NEARLY_48_HOURS),
        "{stamps:?}"
    );
}
