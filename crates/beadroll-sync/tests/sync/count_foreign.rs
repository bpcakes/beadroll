use beadroll_store::memo_path;
use beadroll_test_support::{Machine, Sandbox};

use crate::count::{away_from, counts, damage};
use crate::support::{sandbox, workspace};

struct Pair<'a> {
    sandbox: &'a Sandbox,
    a: &'a Machine,
    b: &'a Machine,
    key: &'a str,
}

impl Pair<'_> {
    fn count(&self, when: &str) -> [Option<String>; 2] {
        [self.a, self.b]
            .map(|machine| counts(machine, self.sandbox, &format!("{} {when}", machine.name())))
    }

    fn nothing_waits(&self, when: &str) {
        let nothing = [Some("0".to_owned()), Some("0".to_owned())];
        assert_eq!(self.count(when), nothing, "{when}");
    }

    fn sync_all(&self) {
        for machine in [self.a, self.b, self.a] {
            machine.bead(["sync"]);
        }
        self.nothing_waits("synced");
    }

    fn foreign_merges_takeovers_and_releases(&self) {
        let (a, b, key) = (self.a, self.b, self.key);
        let claimed = b.run(["claim", key]);
        assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
        self.nothing_waits("b claimed");
        a.bead(["sync"]);
        assert_eq!(counts(a, self.sandbox, "a merged b"), Some("0".into()));
        a.bead(["comments", "add", key, "one", "--offline"]);
        assert_eq!(counts(a, self.sandbox, "a wrote"), Some("1".into()));

        let taken = a.run(["takeover", key, "-r", "mine"]);
        assert_eq!(taken.returncode(), 0, "{}", taken.stderr);
        counts(a, self.sandbox, "a took over");
        let released = a.run(["release", key, "--offline"]);
        assert_eq!(released.returncode(), 0, "{}", released.stderr);
        let waiting = counts(a, self.sandbox, "a released offline").expect("a count");
        assert!(waiting.parse::<i64>().unwrap() > 0, "the release waits");
        a.bead(["sync"]);
        assert_eq!(counts(a, self.sandbox, "a synced"), Some("0".into()));
        b.bead(["sync"]);
        self.nothing_waits("b merged a");
    }

    fn lost_acknowledgements(&self) {
        let (a, b, key) = (self.a, self.b, self.key);
        let lost = b
            .cmd(["claim", key])
            .env("BEAD_TEST_CRASH_AFTER_PUSH", "1")
            .run();
        assert_eq!(lost.returncode(), 99, "{}", lost.stderr);
        self.count("b lost an acknowledgement");
        b.bead(["sync"]);
        assert_eq!(counts(b, self.sandbox, "b synced"), Some("0".into()));

        let died = a
            .cmd(["takeover", key, "-r", "again"])
            .env("BEAD_TEST_CRASH_BEFORE_PUSH", "1")
            .run();
        assert_eq!(died.returncode(), 98, "{}", died.stderr);
        self.count("a died before its push");
        self.sync_all();
    }

    fn a_failed_sync(&self) {
        let origin = self.sandbox.origin();
        let away = away_from(origin);
        std::fs::rename(origin, &away).expect("the remote goes");
        self.a
            .bead(["comments", "add", self.key, "three", "--offline"]);
        self.b
            .bead(["comments", "add", self.key, "four", "--offline"]);
        let waiting = self.count("the remote is away");
        assert!(waiting.iter().all(|count| count.as_deref() != Some("0")));
        assert_ne!(self.a.run(["sync"]).returncode(), 0, "the remote is gone");
        assert_eq!(self.count("after a failed sync"), waiting);
        std::fs::rename(&away, origin).expect("the remote is back");
        self.sync_all();
    }

    fn a_rotated_journal(&self) {
        for text in ["five", "six", "seven"] {
            let written = (self.a)
                .cmd(["comments", "add", self.key, text])
                .env("BEAD_ROTATE_BYTES", "1")
                .run();
            assert_eq!(written.returncode(), 0, "{}", written.stderr);
            let count = counts(self.a, self.sandbox, "a rotated");
            assert_eq!(count.as_deref(), Some("0"));
        }
        self.count("b before it merges the rotation");
        self.b.bead(["sync"]);
        self.nothing_waits("b merged the rotation");
    }

    fn damaged_memos(&self) {
        for how in [
            "an attempt file's fields",
            "garbage",
            "older than every file",
            "trusted for every file",
            "missing",
        ] {
            for machine in [self.a, self.b] {
                let ws = workspace(machine, self.sandbox.origin(), &[]);
                if memo_path(&ws).exists() {
                    damage(&ws, how);
                }
            }
            self.nothing_waits(how);
        }
    }
}

#[test]
fn the_count_is_the_slow_count_after_foreign_merges_takeovers_and_lost_acknowledgements() {
    let sandbox = sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let key = a.bead(["create", "x"]).expect("a create")["id"]
        .as_str()
        .expect("a key")
        .to_owned();
    let b = Machine::new(&sandbox, "b");
    b.bead(["sync"]);
    let pair = Pair {
        sandbox: &sandbox,
        a: &a,
        b: &b,
        key: &key,
    };
    pair.nothing_waits("joined");

    pair.foreign_merges_takeovers_and_releases();
    pair.lost_acknowledgements();
    pair.a_failed_sync();
    pair.a_rotated_journal();
    pair.damaged_memos();
}
