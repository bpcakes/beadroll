use beadroll_store::{glob_ending, read_attempt};
use beadroll_test_support::{Json, Machine, Sandbox, code, executable, json_member};

struct TwoMachines {
    sandbox: Sandbox,
    a: Machine,
    b: Machine,
    key: String,
}

fn setup() -> TwoMachines {
    setup_with(Machine::new)
}

fn setup_with(make: fn(&Sandbox, &str) -> Machine) -> TwoMachines {
    let sandbox = crate::sandbox();
    let a = make(&sandbox, "fences-a");
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "before"]).unwrap();
    let key = created["id"]
        .as_str()
        .expect("the new issue's id")
        .to_owned();
    a.bead(["sync"]);
    let b = make(&sandbox, "fences-b");
    b.bead(["sync"]);
    TwoMachines { sandbox, a, b, key }
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedIssue {
    claimed: bool,
    title: String,
    labels: Vec<String>,
}

fn seen(issue: &Json) -> ObservedIssue {
    let title = json_member(issue, "title").as_str().expect("a title");
    let labels = issue.get("labels").and_then(Json::as_array);
    let labels = labels.unwrap_or_default().iter();
    let labels = labels.map(|label| label.as_str().expect("a label").to_owned());
    ObservedIssue {
        claimed: issue.get("claim").is_some(),
        title: title.to_owned(),
        labels: labels.collect(),
    }
}

impl TwoMachines {
    fn pending_ids(&self) -> Vec<String> {
        let attempts = glob_ending(&self.a.store().join("pending"), ".json");
        attempts
            .iter()
            .flat_map(|path| read_attempt(path, None))
            .map(|event| event["id"].as_str().expect("an event id").to_owned())
            .collect()
    }
}

#[test]
fn rejected_fences_leave_attempt_pending_and_excluded() {
    let s = setup();
    let crash =
        s.a.cmd(["claim", &s.key])
            .env("BEAD_TEST_CRASH_BEFORE_PUSH", "1")
            .run();
    assert_eq!(crash.returncode(), 98, "{}", crash.stderr);
    let before = s.pending_ids();
    assert_eq!(before.len(), 1);
    let hook = s.sandbox.origin().join("hooks").join("pre-receive");
    executable(&hook, "#!/bin/sh\nexit 1\n");
    let refused = s.a.run(["sync", "--json"]);
    assert_eq!(refused.returncode(), 1, "{}", refused.stdout);
    assert_eq!(code(&refused), "REMOTE_REFUSED");
    assert_eq!(s.pending_ids(), before);
    assert!(s.a.show(&s.key).get("claim").is_none());
    assert_eq!(s.a.show(&s.key)["title"].as_str(), Some("before"));
    std::fs::remove_file(&hook).unwrap();
    s.a.bead(["sync"]);
    assert_eq!(s.pending_ids(), Vec::<String>::new());
    assert!(s.a.show(&s.key).get("claim").is_none());
}

#[test]
fn kill_during_local_confirmation_does_not_leave_partial_atomic_update() {
    let s = setup_with(crate::rust_only);
    let update = [
        "update",
        &s.key,
        "--claim",
        "--title",
        "after",
        "--add-label",
        "accepted",
        "--json",
    ];
    let process =
        s.a.cmd(update)
            .env("BEAD_FAILPOINTS", "atomic-write:claims/@always=sigkill")
            .run();
    assert_eq!(
        process.returncode(),
        -9,
        "confirmation fault boundary was not reached: {}",
        process.stderr
    );
    let partial = s.a.show(&s.key);
    s.b.bead(["sync"]);
    let remote = s.b.show(&s.key);
    s.a.bead(["sync"]);
    let recovered = s.a.show(&s.key);
    assert_eq!(recovered["title"].as_str(), Some("after"));
    assert_eq!(
        json_member(&recovered, "labels"),
        &Json::Array(vec![Json::from("accepted")])
    );
    assert_eq!(
        json_member(&recovered, "claim"),
        json_member(&remote, "claim")
    );
    let none = ObservedIssue {
        claimed: false,
        title: "before".to_owned(),
        labels: Vec::new(),
    };
    let all = ObservedIssue {
        claimed: true,
        title: "after".to_owned(),
        labels: vec!["accepted".to_owned()],
    };
    let partial = seen(&partial);
    assert!(
        partial == none || partial == all,
        "SIGKILL leaves accepted claim visible while other events of the transaction remain only \
         pending: {partial:?}"
    );
    assert_eq!(
        s.a.bead(["info"]).unwrap()["integrity"],
        Json::Array(Vec::new()),
        "a half-written attempt file must never be read as events"
    );
}
