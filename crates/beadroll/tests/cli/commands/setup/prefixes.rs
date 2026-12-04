//! A tracker keeps the prefix it was started with: `init --prefix` over a tracker already here, or
//! one it joins, answers with the tracker's own prefix and says the one given is not applied, in
//! its lines and under `--json`, rather than answering as if it had been; `--dry-run` says the same.

use beadroll_test_support::{Json, Machine, json_id};

use super::json;

/// The line `init --prefix other` adds over a tracker whose prefix is `ex`.
const NOT_APPLIED: &str =
    "--prefix 'other' is not applied: this tracker's prefix is 'ex', given when it was started";

/// The lines of `init` with `args` on `machine` that say a prefix is not applied.
fn said(machine: &Machine, args: &[&str]) -> Vec<String> {
    let run = machine.run(args);
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    (run.stdout.lines())
        .filter(|line| line.contains("not applied"))
        .map(str::to_owned)
        .collect()
}

/// The prefix the `--json` answer of `init` with `args` on `machine`, whose tracker's prefix is
/// `ex`, marks as not applied, if any.
fn marked(machine: &Machine, args: &[&str]) -> Option<Json> {
    let answer = json(machine, args);
    assert_eq!(answer["prefix"], Json::from("ex"), "{args:?}: {answer:?}");
    answer.get("prefix_not_applied").cloned()
}

/// An init given another prefix than its tracker's, a repeat here or a join of the tracker the
/// remote publishes, keeps the tracker's and says the prefix given is not applied, in its lines
/// and under `--json`: it answered as if all were well. The tracker's own prefix given again, or
/// none, says nothing of it, joining or not.
#[test]
fn a_prefix_given_to_a_tracker_that_has_one_is_said_not_to_apply() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let (other, same, none) = (
        &["init", "--prefix", "other"][..],
        &["init", "--prefix", "ex"][..],
        &["init"][..],
    );
    // b joins under `--json` and c in its lines; then each finds the tracker here
    let b = Machine::new(&sandbox, "b");
    assert_eq!(marked(&b, other), Some(Json::from("other")));
    let c = Machine::new(&sandbox, "c");
    assert_eq!(said(&c, other), [NOT_APPLIED]);
    for machine in [&a, &b, &c] {
        assert_eq!(said(machine, other), [NOT_APPLIED]);
        assert_eq!(marked(machine, other), Some(Json::from("other")));
        let made = json_id(&json(machine, &["create", "keyed"]));
        assert!(made.starts_with("ex-"), "{made}");
        for args in [same, none] {
            assert_eq!(said(machine, args), [""; 0], "{args:?}");
            assert_eq!(marked(machine, args), None, "{args:?}");
        }
    }
    let d = Machine::new(&sandbox, "d");
    assert_eq!(marked(&d, same), None);
    let e = Machine::new(&sandbox, "e");
    assert_eq!(said(&e, none), [""; 0]);
}

/// `init --import --dry-run --prefix` over a tracker here says the prefix would not be applied,
/// and its `--json` marks it, as the init it plans would.
#[test]
fn a_dry_run_says_a_prefix_would_not_apply_to_the_tracker_here() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    json(&a, &["init", "--prefix", "ex"]);
    let export = sandbox.root().join("issues.jsonl");
    std::fs::write(
        &export,
        "{\"id\":\"bd-1\",\"title\":\"x\",\"status\":\"open\",\"priority\":2,\"issue_type\":\
         \"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}\n",
    )
    .unwrap();
    let export = export.to_str().unwrap();
    let planned = |prefix: &[&str]| {
        let args: Vec<&str> = (["init", "--import", export, "--dry-run"].into_iter())
            .chain(prefix.iter().copied())
            .collect();
        let run = a.run(&args);
        assert_eq!(run.returncode(), 0, "{}", run.stderr);
        (run.stdout, json(&a, &args))
    };
    let (lines, answer) = planned(&["--prefix", "other"]);
    assert!(
        (lines.lines())
            .any(|line| line
                == "--prefix 'other' would not be applied: this tracker's prefix is 'ex'."),
        "{lines}"
    );
    assert_eq!(
        answer["prefix_not_applied"],
        Json::from("other"),
        "{answer:?}"
    );
    for prefix in [&["--prefix", "ex"][..], &[]] {
        let (lines, answer) = planned(prefix);
        assert!(!lines.contains("applied"), "{prefix:?}: {lines}");
        let marked = answer.get("prefix_not_applied");
        assert!(marked.is_none(), "{prefix:?}: {answer:?}");
    }
}
