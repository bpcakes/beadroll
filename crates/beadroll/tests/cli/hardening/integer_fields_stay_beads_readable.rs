use beadroll_test_support::{Json, Machine, json};

use super::{assert_invalid_fields, assert_validation};

#[test]
fn writes_refuse_booleans_and_estimates_beads_cannot_read() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "integers").initialized("ex");
    let cases = [
        ("prio-true", json!({"priority": true})),
        ("prio-false", json!({"priority": false})),
        ("est-bool", json!({"estimated_minutes": false})),
        ("est-neg", json!({"estimated_minutes": (-7)})),
        ("est-big", json!({"estimated_minutes": (2_147_483_648_i64)})),
    ];
    assert_invalid_fields(&sandbox, &m, cases);
    for value in ["-7", "2147483648"] {
        let estimate = format!("--estimate={value}");
        assert_validation(
            &m.run(["create", "e", &estimate, "--json"]),
            &format!("create {estimate}"),
        );
    }
    let created = m.bead(["create", "ok", "--estimate=0"]).unwrap();
    let key = created["id"].as_str().unwrap().to_owned();
    m.bead(["sync"]);
    for args in [
        vec!["update", key.as_str(), "--estimate=-7"],
        vec!["update", key.as_str(), "--claim", "--estimate=-7"],
    ] {
        let all = args.iter().copied().chain(["--json"]);
        assert_validation(&m.run(all), &args.join(" "));
    }
    let issue = m.show(&key);
    let estimate = issue.get("estimated_minutes").and_then(Json::as_i64);
    assert_eq!(
        (estimate, issue["status"].as_str()),
        (Some(0), Some("open")),
        "refused whole, no claim"
    );
    m.bead(["create", "edge", "--estimate=2147483647"]);
    assert!(!m.export().contains("\"priority\":true"));
}
