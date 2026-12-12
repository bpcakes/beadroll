use std::path::{Path, PathBuf};

use beadroll_core::json::{Format, Object, write};
use beadroll_test_support::{Json, Machine, Run, git, json, json_line, parse_json, path_text};

fn outcome(run: &Run) -> String {
    if run.returncode() != 0 {
        return run.stderr.trim().chars().take(200).collect();
    }
    let claimed = parse_json(&run.stdout).unwrap_or_else(|error| panic!("{error}: {}", run.stdout));
    let claim = claimed[0]
        .get("claim")
        .unwrap_or_else(|| panic!("no claim in {claimed:?}"));
    let owner = claim
        .get("owner")
        .unwrap_or_else(|| panic!("no owner in {claim:?}"));
    format!("confirmed owner {}", owner.as_str().expect("an owner"))
}

fn read_object(path: &Path) -> Object {
    let read = std::fs::read_to_string(path).unwrap();
    match parse_json(&read) {
        Ok(Json::Object(members)) => *members,
        other => panic!(
            "{} is not a JSON object ({other:?}): {read}",
            path.display()
        ),
    }
}

fn init_with(machine: &Machine, options: &[&str], members: Json) -> PathBuf {
    machine.bead(
        ["init", "--prefix", "ex", "--tracked"]
            .iter()
            .chain(options),
    );
    let path = machine.checkout().join(".beadroll.json");
    let mut config = read_object(&path);
    let Json::Object(members) = members else {
        panic!("{members:?} is not an object");
    };
    config.extend(*members);
    let written = write(&Json::from(config), Format::INDENTED).expect("a config");
    std::fs::write(&path, written + "\n").unwrap();
    path
}

#[test]
fn reinit_keeps_where_false_ref_and_unknown_keys() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "reinit");
    let config_path = init_with(
        &m,
        &[],
        json!({"where": false, "ref": "refs/beads/team", "later_key": 1}),
    );
    let other = sandbox.bare("other.git");
    m.bead(["init", "--tracked", "--remote", path_text(&other)]);
    m.bead(["create", "after re-init"]);
    let rewritten = read_object(&config_path);
    let last = crate::fixtures::last_event(&m);
    let last = last.as_object().expect("an event");
    assert_eq!(
        rewritten.get("remote"),
        Some(&Json::from(path_text(&other)))
    );
    assert_eq!(
        (
            rewritten.get("where"),
            rewritten.get("ref"),
            rewritten.get("later_key")
        ),
        (
            Some(&json!(false)),
            Some(&json!("refs/beads/team")),
            Some(&json!(1))
        ),
        "init --tracked dropped hand-set keys: {rewritten:?}"
    );
    assert!(
        !last.contains_key("where"),
        "the `where: false` opt-out was dropped: the event records branch and commit"
    );
}

#[test]
fn reinit_does_not_move_the_checkout_to_another_ref() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "reinit-a");
    let b = Machine::new(&sandbox, "reinit-b");
    let origin = path_text(sandbox.origin());
    init_with(&a, &["--remote", origin], json!({"ref": "refs/beads/team"}));
    crate::fixtures::commit_tracked_file(&a, "tracker");
    git(["pull", "-q", "origin", "main"], Some(b.checkout()));
    let key = a.create("shared work");
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["init", "--tracked", "--remote", origin]);
    let claims: Vec<_> = [&a, &b]
        .into_iter()
        .map(|m| {
            m.cmd(["claim", &key, "--json"])
                .thread(format!("{}-agent", m.name()))
                .run()
        })
        .collect();
    let outcomes: Vec<String> = claims.iter().map(outcome).collect();
    let mut codes: Vec<i32> = claims.iter().map(|run| run.returncode()).collect();
    codes.sort_unstable();
    assert_eq!(
        codes,
        [0, 1],
        "both machines hold a confirmed claim on the same issue: {}",
        outcomes.join(" | ")
    );
    let info = a.bead(["info"]).expect("info prints a record");
    assert_eq!(
        info.get("ref").expect("info reports the ref"),
        &json!("refs/beads/team")
    );
}

#[test]
fn reinit_does_not_write_back_a_hand_set_password() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "reinit-pw");
    let config_path = init_with(
        &m,
        &[],
        json!({"remote": "https://alice:supersecret@example.invalid/x.git", "where": false}),
    );
    m.bead(["init", "--tracked"]);
    let rewritten = Json::from(read_object(&config_path));
    let dumped = json_line(&rewritten);
    assert!(!dumped.contains("supersecret"), "{dumped}");
    assert_eq!(
        rewritten.get("where"),
        Some(&json!(false)),
        "init --tracked dropped `where`: {rewritten:?}"
    );
}
