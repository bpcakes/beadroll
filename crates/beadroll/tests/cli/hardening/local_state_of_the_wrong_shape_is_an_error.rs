use beadroll_test_support::{Machine, Run, Sandbox, parse_json};

fn setup(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "x"]).expect("create prints the issue");
    let key = created["id"].as_str().expect("the issue's id").to_owned();
    a.bead(["sync"]);
    (a, key)
}

fn answered(proc: &Run, what: &str) {
    assert!(!proc.crashed(), "{what}: {}", proc.stderr);
    if proc.returncode() != 0 {
        let start = proc.stderr.char_indices().rev().nth(299);
        let tail = &proc.stderr[start.map_or(0, |(at, _)| at)..];
        let document = parse_json(&proc.stderr).ok();
        let error = document.as_ref().and_then(|d| d.get("error"));
        let error = error.unwrap_or_else(|| {
            panic!(
                "{what}: exit {} without a structured error: {tail}",
                proc.returncode()
            )
        });
        let code = error.get("code").and_then(|code| code.as_str());
        assert!(code.is_some(), "{what}: {}", proc.stderr);
    }
}

#[test]
fn non_string_meta_remote_is_not_a_traceback() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    let meta = a.store().join("meta.json");
    let saved = std::fs::read_to_string(&meta).unwrap();
    let bodies = [
        r#"{"remote": 5}"#,
        r#"{"remote": ["x"]}"#,
        r#"{"remote": true}"#,
        r#"{"remote": {"a": 1}}"#,
    ];
    let commands: [&[&str]; 4] = [&["info"], &["sync"], &["claim", &key], &["release", &key]];
    for body in bodies {
        std::fs::write(&meta, body).unwrap();
        for argv in commands {
            let proc = a.run(argv.iter().chain(&["--json"]));
            answered(&proc, &format!("meta={body} {argv:?}"));
        }
    }
    std::fs::write(&meta, &saved).unwrap();
    a.bead(["claim", &key]);
    std::fs::write(&meta, r#"{"remote": 5}"#).unwrap();
    let closed = a.run(["close", &key]);
    std::fs::write(&meta, &saved).unwrap();
    answered(&closed, "owner close with a non-string meta remote");
    assert_eq!(
        closed.returncode(),
        0,
        "a close that was recorded must not be reported as failed: {}",
        closed.stderr
    );
    assert!(
        closed.stdout.contains("not yet published"),
        "{}",
        closed.stdout
    );
    assert_eq!(a.show(&key)["status"].as_str(), Some("closed"));
}

#[test]
fn replica_json_that_is_not_an_object_is_not_a_traceback() {
    let sandbox = crate::sandbox();
    let (a, key) = setup(&sandbox);
    a.bead(["claim", &key]);
    let replica = a.home().join("replica.json");
    let saved = std::fs::read_to_string(&replica).unwrap();
    for body in [r#"["x"]"#, "5", "null", r#""s""#] {
        std::fs::write(&replica, body).unwrap();
        for argv in [["claims"], ["machines"], ["log"]] {
            let proc = a.run(argv.iter().chain(&["--json"]));
            answered(&proc, &format!("replica={body} {argv:?}"));
        }
    }
    std::fs::write(&replica, saved).unwrap();
}
