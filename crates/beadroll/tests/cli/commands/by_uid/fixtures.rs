use beadroll_test_support::{Json, Machine, Sandbox, code, json_id, parse_json};

pub(super) const NO_REBUILD: &str = "ownership.before-transaction=exit(97)";

#[track_caller]
pub(super) fn retry_without_rebuild(machine: &Machine, args: &[&str]) -> Json {
    let run = machine.cmd(args).env("BEAD_FAILPOINTS", NO_REBUILD).run();
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    parse_json(&run.stdout).expect("JSON output")
}

pub(super) fn uid_of(value: &Json) -> String {
    value["uid"]
        .as_str()
        .expect("issue JSON has a string uid")
        .to_owned()
}

pub(super) fn bead_json(m: &Machine, args: &[&str]) -> Json {
    let run = m.run(std::iter::once("--json").chain(args.iter().copied()));
    assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
    parse_json(&run.stdout).expect("valid JSON output")
}

pub(super) fn assert_code(m: &Machine, args: &[&str], expected: &str) {
    let run = m.run(std::iter::once("--json").chain(args.iter().copied()));
    assert_eq!(run.returncode(), 1, "{args:?}: {run:?}");
    assert!(run.stdout.is_empty(), "{args:?}: {}", run.stdout);
    assert_eq!(code(&run), expected, "{args:?}: {}", run.stderr);
}

pub(super) fn two_machines(sandbox: &Sandbox) -> (Machine, Machine, String, String) {
    let a = crate::rust_only(sandbox, "a");
    let b = crate::rust_only(sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let parent = a.bead(["create", "Parent", "-t", "epic"]).unwrap();
    let parent_key = json_id(&parent);
    let parent_uid = uid_of(&parent);
    (a, b.synced(), parent_key, parent_uid)
}

pub(super) fn child_by_uid(machine: &Machine, title: &str, parent: &str, options: &[&str]) -> Json {
    let args = ["create", title, "--by-uid", "--parent", parent];
    machine
        .bead(args.iter().chain(options))
        .expect("a new child")
}

pub(super) struct CollidingChildren {
    pub(super) a: Machine,
    pub(super) b: Machine,
    pub(super) first: String,
    pub(super) second: String,
    pub(super) child_a_uid: String,
    pub(super) child_b_uid: String,
}

impl CollidingChildren {
    pub(super) fn assert_untouched(&self, uid: &str, key: &str, title: &str) {
        let shown = self.b.bead(["show", "--by-uid", uid]).unwrap();
        let issue = &shown[0];
        assert_eq!(issue["id"].as_str(), Some(key));
        assert_eq!(issue["title"].as_str(), Some(title));
        assert!(issue.get("claim").is_none(), "{shown:?}");
    }

    pub(super) fn new(sandbox: &Sandbox, peer_options: &[&str]) -> Self {
        let (a, b, parent_key, parent_uid) = two_machines(sandbox);
        let child_a = child_by_uid(&a, "From A", &parent_uid, &["--offline"]);
        let child_b = child_by_uid(&b, "From B", &parent_uid, peer_options);
        let first = format!("{parent_key}.1");
        let second = format!("{parent_key}.2");
        assert_eq!(json_id(&child_a), first);
        assert_eq!(json_id(&child_b), first);

        Self {
            a,
            b,
            first,
            second,
            child_a_uid: uid_of(&child_a),
            child_b_uid: uid_of(&child_b),
        }
    }
}
