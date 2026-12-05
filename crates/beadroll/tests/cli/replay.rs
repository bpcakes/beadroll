mod thread_ownership {

    use beadroll_test_support::{Machine, code};

    #[test]
    fn distinct_threads_with_shared_first_eight_characters_are_not_same_owner() {
        let sandbox = crate::sandbox();
        let a = Machine::new(&sandbox, "ownership");
        a.bead(["init", "--prefix", "au"]);
        let created = a.bead(["create", "thread ownership"]).expect("the issue");
        let issue = created["id"].as_str().expect("the issue's id").to_owned();
        let claim = a.cmd(["claim", &issue]);
        claim.thread("01a0c450-0001-7000-8000-000000000001").json();
        let release = a.cmd(["release", &issue, "--json"]);
        let proc = release.thread("01a0c450-0002-7000-8000-000000000002").run();
        assert_ne!(
            proc.returncode(),
            0,
            "different thread sharing displayed 8-char prefix released the claim"
        );
        assert_eq!(code(&proc), "NOT_OWNER");
    }
}

mod merged_cycles {
    use std::collections::BTreeSet;

    use beadroll_test_support::{Machine, json, printed_id};

    #[test]
    fn merged_parent_cycle_matches_br_readiness() {
        let sandbox = crate::sandbox();
        let (a, b) = (Machine::new(&sandbox, "a"), Machine::new(&sandbox, "b"));
        a.bead(["init", "--prefix", "ex"]);
        let x = printed_id(a.bead(["create", "first task"]));
        let y = printed_id(a.bead(["create", "second task"]));
        a.bead(["sync"]);
        b.bead(["sync"]);
        a.bead(["update", &x, "--parent", &y]);
        b.bead(["update", &y, "--parent", &x]);
        for m in [&a, &b, &a, &b] {
            m.bead(["sync"]);
        }
        let cycles = a
            .bead(["dep", "cycles"])
            .expect("bead dep cycles prints a record");
        assert_eq!(cycles["count"], json!(1));
        assert_eq!(
            a.ready(),
            BTreeSet::from([x, y]),
            "non-epic parent cycles match br 0.5.7 readiness"
        );
    }
}
