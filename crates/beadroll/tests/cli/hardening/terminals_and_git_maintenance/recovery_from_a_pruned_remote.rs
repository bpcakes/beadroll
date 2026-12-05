use beadroll_test_support::Machine;

use super::converge_and_compare;

#[test]
fn resetting_the_ref_to_the_last_valid_commit_converges_without_loss() {
    let sandbox = crate::sandbox();
    let [a, b, c] = ["a", "b", "c"].map(|name| Machine::new(&sandbox, name));
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let id = |created: Option<beadroll_test_support::Json>| {
        let created = created.expect("an issue");
        created["id"].as_str().expect("an id").to_owned()
    };
    let key = id(a.bead(["create", "work"]));
    let other = id(a.bead(["create", "other"]));
    for machine in [&a, &b, &c] {
        machine.bead(["sync"]);
    }
    let valid = sandbox.remote_journal().expect("a journal published");
    c.bead(["claim", &key]);
    let tip = sandbox.remote_journal().expect("a journal published");
    assert_ne!(tip, valid);
    assert_eq!(
        sandbox
            .origin_git(["rev-parse", format!("{tip}^").as_str()])
            .trim(),
        valid
    );
    let loose = sandbox
        .origin()
        .join("objects")
        .join(&tip[..2])
        .join(&tip[2..]);
    assert!(loose.exists(), "{}", loose.display());
    std::fs::remove_file(&loose).unwrap();
    let outage = b.run(["claim", &other, "--json"]);
    assert_eq!(outage.returncode(), 1, "{}{}", outage.stdout, outage.stderr);
    sandbox.origin_git(["update-ref", "refs/beads/journal", valid.as_str()]);
    for machine in [&c, &a, &b] {
        machine.bead(["sync"]);
    }
    let claims = converge_and_compare(&[&a, &b, &c], sandbox.origin());
    let confirmed: Vec<&(String, String, String)> = claims["a"]
        .iter()
        .filter(|(_, _, state)| state == "confirmed")
        .collect();
    assert_eq!(confirmed.len(), 1, "{claims:?}");
    assert_eq!(confirmed[0].0, key);
    assert!(confirmed[0].1.contains("c-thread"), "{claims:?}");
    let listed = b.bead(["list", "--all", "--limit", "0"]).expect("a list");
    let issues = listed["issues"].as_array().expect("a list of issues");
    let mut titles: Vec<&str> = issues
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title"))
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["other", "work"]);
}
